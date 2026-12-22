//! Caller-buffered scanline rendering into a pluggable zlib encoder, plus the
//! non-seekable [`ScanlineUploadGenerator`] bridge to `od_proto::image_upload` (`OD-114` / `OD-117`).

use crate::{ScanlinePacker, ScanlineShape, ScanlineSource, ScanlineWriteError};
use od_proto::compress::{EncodeProgress, EncodeStatus, ZlibEncoder};
use od_proto::image_upload::NonSeekableUploadGenerator;
use od_proto::pipe_sender::PullChunk;
use od_proto::upload_policy::UploadEncoding;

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

/// Zero-sized placeholder [`ZlibEncoder`] for raw-only [`ScanlineUploadGenerator`] instances.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoZlibEncoder;

impl ZlibEncoder for NoZlibEncoder {
    type Error = core::convert::Infallible;

    fn encode(
        &mut self,
        _input: &[u8],
        _output: &mut [u8],
        _finish: bool,
    ) -> Result<EncodeProgress, Self::Error> {
        Ok(EncodeProgress {
            consumed: 0,
            written: 0,
            status: EncodeStatus::Finished,
        })
    }
}

enum GeneratorMode<'a, 'profile, Z> {
    Raw(ScanlinePacker<'profile>),
    Compressed {
        stream: CompressedFrameStream<'a, 'profile>,
        encoder: Z,
    },
}

/// Non-seekable sequential generator bridging [`ScanlineSource`] + [`ScanlinePacker`] (and
/// optional [`CompressedFrameStream`]) directly to `od_proto::image_upload::SequentialUploadSource`
/// (`OD-114` / `OD-117`).
///
/// - Never allocates a framebuffer or seeks into a live zlib stream.
/// - Distinguishes known uncompressed byte size (`declared_len(Uncompressed)`) from the unknown
///   final length of a live zlib stream (`declared_len(Compressed) == None`).
/// - When `allow_raw_fallback` is `true` (deterministic `ScanlineSource`), `reset_to_raw` discards
///   the rejected zlib stream and rewinds `ScanlinePacker` to byte `0` so Direct compression
///   refusal recovers cleanly to raw packing.
pub struct ScanlineUploadGenerator<'a, 'profile, S, Z = NoZlibEncoder> {
    mode: Option<GeneratorMode<'a, 'profile, Z>>,
    source: S,
    shape: ScanlineShape,
    pixel_scratch: &'a mut [u8],
    uncompressed_len: u32,
    allow_raw_fallback: bool,
}

impl<'a, 'profile, S: ScanlineSource> ScanlineUploadGenerator<'a, 'profile, S, NoZlibEncoder> {
    /// Construct an uncompressed-only sequential pull generator.
    pub fn new_raw(
        packer: ScanlinePacker<'profile>,
        source: S,
        shape: ScanlineShape,
        pixel_scratch: &'a mut [u8],
    ) -> Result<Self, CompressedStreamInitError> {
        if packer.bytes_written() != 0 {
            return Err(CompressedStreamInitError::PackerAlreadyStarted);
        }
        let Ok(uncompressed_len) = u32::try_from(packer.total_bytes()) else {
            return Err(CompressedStreamInitError::FrameTooLarge);
        };
        Ok(Self {
            mode: Some(GeneratorMode::Raw(packer)),
            source,
            shape,
            pixel_scratch,
            uncompressed_len,
            allow_raw_fallback: true,
        })
    }
}

impl<'a, 'profile, S: ScanlineSource, Z: ZlibEncoder> ScanlineUploadGenerator<'a, 'profile, S, Z> {
    /// Construct a streaming compressed pull generator.
    ///
    /// Set `allow_raw_fallback = true` when `source` is deterministic/replayable across a
    /// `ScanlinePacker::reset` (such as `ReplayDrawTargetSource` or `PatchedScanlineSource`),
    /// or `false` if `source` is single-pass and cannot replay raw scanlines on refusal.
    pub fn new_compressed(
        packer: ScanlinePacker<'profile>,
        raw_scratch: &'a mut [u8],
        source: S,
        encoder: Z,
        shape: ScanlineShape,
        pixel_scratch: &'a mut [u8],
        allow_raw_fallback: bool,
    ) -> Result<Self, CompressedStreamInitError> {
        let stream = CompressedFrameStream::new(packer, raw_scratch)?;
        let uncompressed_len = stream.total_size();
        Ok(Self {
            mode: Some(GeneratorMode::Compressed { stream, encoder }),
            source,
            shape,
            pixel_scratch,
            uncompressed_len,
            allow_raw_fallback,
        })
    }

    pub const fn source(&self) -> &S {
        &self.source
    }

    pub fn source_mut(&mut self) -> &mut S {
        &mut self.source
    }
}

impl<S: ScanlineSource, Z: ZlibEncoder> NonSeekableUploadGenerator
    for ScanlineUploadGenerator<'_, '_, S, Z>
{
    type Error = CompressedStreamError<S::Error, Z::Error>;

    fn active_encoding(&self) -> UploadEncoding {
        match &self.mode {
            Some(GeneratorMode::Compressed { .. }) => UploadEncoding::Compressed,
            Some(GeneratorMode::Raw(_)) | None => UploadEncoding::Uncompressed,
        }
    }

    fn supports_raw_fallback(&self) -> bool {
        self.allow_raw_fallback
    }

    fn declared_len(&self, encoding: UploadEncoding) -> Option<u32> {
        match encoding {
            UploadEncoding::Uncompressed if self.has_raw() => Some(self.uncompressed_len),
            _ => None,
        }
    }

    fn reset_to_raw(&mut self) -> Result<(), Self::Error> {
        if !self.allow_raw_fallback {
            return Err(CompressedStreamError::Failed);
        }
        let Some(prev) = self.mode.take() else {
            return Err(CompressedStreamError::Failed);
        };
        let mut packer = match prev {
            GeneratorMode::Raw(p) => p,
            GeneratorMode::Compressed { stream, .. } => stream.packer,
        };
        packer.reset();
        self.mode = Some(GeneratorMode::Raw(packer));
        Ok(())
    }

    fn pull_bytes(&mut self, out: &mut [u8]) -> Result<PullChunk, Self::Error> {
        if out.is_empty() {
            return Err(CompressedStreamError::EmptyOutput);
        }
        let Some(mode) = &mut self.mode else {
            return Err(CompressedStreamError::Failed);
        };
        match mode {
            GeneratorMode::Raw(packer) => {
                if packer.is_complete() {
                    return Ok(PullChunk::Eof);
                }
                let written = packer
                    .write_next(&mut self.source, self.shape, self.pixel_scratch, out)
                    .map_err(CompressedStreamError::Render)?;
                if written == 0 {
                    if packer.is_complete() {
                        Ok(PullChunk::Eof)
                    } else {
                        Err(CompressedStreamError::InvalidProgress)
                    }
                } else {
                    Ok(PullChunk::Chunk {
                        len: written,
                        final_chunk: packer.is_complete(),
                    })
                }
            }
            GeneratorMode::Compressed { stream, encoder } => loop {
                let progress = stream.next_payload(
                    &mut self.source,
                    encoder,
                    self.shape,
                    self.pixel_scratch,
                    out,
                )?;
                if progress.written != 0 {
                    return Ok(PullChunk::Chunk {
                        len: progress.written,
                        final_chunk: progress.finished,
                    });
                }
                if progress.finished {
                    return Ok(PullChunk::Eof);
                }
            },
        }
    }
}

impl<S: ScanlineSource, Z: ZlibEncoder> ScanlineUploadGenerator<'_, '_, S, Z> {
    fn has_raw(&self) -> bool {
        matches!(self.mode, Some(GeneratorMode::Raw(_))) || self.allow_raw_fallback
    }
}
