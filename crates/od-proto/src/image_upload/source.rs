//! Unified byte-source boundary for [`super::ImageUpload`] (`OD-114` / `OD-117`).
//!
//! Supports per-call slices, bounded random-access readers (such as external SPI flash
//! without a full-frame RAM copy), and non-seekable sequential pull generators backed
//! by caller-sized replay storage.

use core::num::NonZeroU16;

use crate::pipe_sender::{
    next_pipe_chunk_len, PipePayloadSource, PipeSourceError, PullChunk, SequentialByteSource,
    SequentialReplayBuffer,
};
use crate::sack::{FrameIndex, MAX_SACK_WINDOW};
use crate::upload_policy::UploadEncoding;

use super::UploadSourceError;

/// Unified byte-source boundary for [`super::ImageUpload`], usable with slices, external SPI flash,
/// and non-seekable sequential pull generators (`OD-114` / `OD-117`).
///
/// ### Failure & Preflight Rules
/// - `OutputTooSmall` and `ReplayFull` MUST leave the source cursor and retained slots unchanged.
/// - `restart_raw_fallback` MUST fail with `RawFallbackUnsupported` when no raw uncompressed
///   representation exists — implementations MUST NEVER serve compressed bytes as `Uncompressed`.
pub trait UploadSource {
    type Error;

    /// Returns `true` if `encoding` (`Compressed` or `Uncompressed`) can be produced.
    fn has_encoding(&self, encoding: UploadEncoding) -> bool;

    /// Returns the known total byte length of `encoding`, or `None` for live streaming encoders.
    fn declared_len(&self, encoding: UploadEncoding) -> Option<u32>;

    /// Maximum number of Pipe frames (`1..=32`) this source can retain simultaneously for replay.
    fn replay_capacity_frames(&self) -> u8;

    /// Select the initial encoding chosen by `ImageUpload` before the first frame is polled.
    fn select_encoding(
        &mut self,
        encoding: UploadEncoding,
    ) -> Result<(), UploadSourceError<Self::Error>>;

    /// Switch from a refused `Compressed` Direct attempt to `Uncompressed` raw bytes at offset `0`.
    fn restart_raw_fallback(&mut self) -> Result<(), UploadSourceError<Self::Error>>;

    /// Pull the next sequential chunk of up to `max_len` bytes for Direct `CMD_DIRECT_WRITE_DATA`.
    fn pull_direct_chunk(
        &mut self,
        max_len: usize,
        out: &mut [u8],
    ) -> Result<PullChunk, UploadSourceError<Self::Error>>;

    /// Pull and retain the next sequential chunk of up to `payload_cap` bytes for Pipe `idx`.
    fn pipe_pull_next(
        &mut self,
        idx: FrameIndex,
        payload_cap: usize,
        out: &mut [u8],
    ) -> Result<PullChunk, UploadSourceError<Self::Error>>;

    /// Re-read a previously retained Pipe chunk `idx` into `out`.
    fn pipe_read_retained(
        &mut self,
        idx: FrameIndex,
        out: &mut [u8],
    ) -> Result<usize, UploadSourceError<Self::Error>>;

    /// Release retained Pipe replay storage strictly below `safe_bound`.
    fn pipe_release_below(&mut self, safe_bound: FrameIndex);
}

pub(super) struct SourceAsPipe<'a, S: UploadSource>(pub(super) &'a mut S);

impl<S: UploadSource> PipePayloadSource for SourceAsPipe<'_, S> {
    type Error = UploadSourceError<S::Error>;

    fn replay_capacity_frames(&self) -> u8 {
        self.0.replay_capacity_frames()
    }

    fn pull_next(
        &mut self,
        idx: FrameIndex,
        payload_cap: usize,
        payload_out: &mut [u8],
    ) -> Result<PullChunk, PipeSourceError<Self::Error>> {
        self.0
            .pipe_pull_next(idx, payload_cap, payload_out)
            .map_err(|e| match e {
                UploadSourceError::OutputTooSmall => PipeSourceError::OutputTooSmall,
                UploadSourceError::ReplayFull => PipeSourceError::ReplayFull,
                UploadSourceError::ReplayUnavailable(i) => PipeSourceError::ReplayUnavailable(i),
                other => PipeSourceError::Source(other),
            })
    }

    fn read_retained(
        &mut self,
        idx: FrameIndex,
        payload_out: &mut [u8],
    ) -> Result<usize, PipeSourceError<Self::Error>> {
        self.0
            .pipe_read_retained(idx, payload_out)
            .map_err(|e| match e {
                UploadSourceError::OutputTooSmall => PipeSourceError::OutputTooSmall,
                UploadSourceError::ReplayUnavailable(i) => PipeSourceError::ReplayUnavailable(i),
                other => PipeSourceError::Source(other),
            })
    }

    fn release_below(&mut self, safe_bound: FrameIndex) {
        self.0.pipe_release_below(safe_bound);
    }
}

/// Bounded random-access reader trait usable with external SPI flash or slices without a
/// full-frame RAM copy.
pub trait RandomAccessBytes {
    type Error;

    /// Total byte length of `encoding`, or `None` if that representation is absent.
    fn byte_len(&self, encoding: UploadEncoding) -> Option<u32>;

    /// Read at `offset` into `out`, returning the number of bytes actually populated.
    ///
    /// [`RandomAccessUploadSource`] verifies exact length stability and `actual == out.len()`,
    /// mapping any short/over read to [`UploadSourceError::ShortRead`].
    fn read_at(
        &mut self,
        encoding: UploadEncoding,
        offset: u32,
        out: &mut [u8],
    ) -> Result<usize, Self::Error>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RetainedRangeSlot {
    offset: u32,
    logical: u32,
    len: NonZeroU16,
}

/// Slice-free cursor and 32-slot descriptor table for [`RandomAccessUploadSource`] (`416` bytes).
///
/// Stores only `(offset, logical, NonZeroU16)` descriptors — zero payload bytes are copied into
/// RAM for Pipe retransmission, even at window 32 over external SPI flash.
#[derive(Clone, Debug)]
pub struct RandomAccessSourceState {
    pinned_raw_len: Option<u32>,
    pinned_compressed_len: Option<u32>,
    active_encoding: UploadEncoding,
    initialized: bool,
    slots_dirty: bool,
    cursor: u32,
    slots: [Option<RetainedRangeSlot>; MAX_SACK_WINDOW],
    replay_cap: u8,
}

impl Default for RandomAccessSourceState {
    fn default() -> Self {
        Self::new()
    }
}

impl RandomAccessSourceState {
    pub const fn new() -> Self {
        Self::with_replay_capacity(MAX_SACK_WINDOW as u8)
    }

    pub const fn with_replay_capacity(replay_cap: u8) -> Self {
        let cap = if replay_cap == 0 {
            1
        } else if replay_cap as usize > MAX_SACK_WINDOW {
            MAX_SACK_WINDOW as u8
        } else {
            replay_cap
        };
        Self {
            pinned_raw_len: None,
            pinned_compressed_len: None,
            active_encoding: UploadEncoding::Uncompressed,
            initialized: false,
            slots_dirty: false,
            cursor: 0,
            slots: [None; MAX_SACK_WINDOW],
            replay_cap: cap,
        }
    }

    pub const fn cursor(&self) -> u32 {
        self.cursor
    }

    pub const fn active_encoding(&self) -> UploadEncoding {
        self.active_encoding
    }

    fn clear_slots(&mut self) {
        if self.slots_dirty {
            self.slots = [None; MAX_SACK_WINDOW];
            self.slots_dirty = false;
        }
    }

    fn ensure_pinned<R: RandomAccessBytes>(&mut self, reader: &R) {
        if !self.initialized {
            self.pinned_raw_len = reader.byte_len(UploadEncoding::Uncompressed);
            self.pinned_compressed_len = reader.byte_len(UploadEncoding::Compressed);
            if self.pinned_raw_len.is_none() && self.pinned_compressed_len.is_some() {
                self.active_encoding = UploadEncoding::Compressed;
            }
            self.initialized = true;
        }
    }

    fn pinned_len_for(&self, encoding: UploadEncoding) -> Option<u32> {
        match encoding {
            UploadEncoding::Uncompressed => self.pinned_raw_len,
            UploadEncoding::Compressed => self.pinned_compressed_len,
        }
    }

    fn verify_stable_len<R: RandomAccessBytes>(
        &mut self,
        reader: &R,
        encoding: UploadEncoding,
    ) -> Result<u32, UploadSourceError<R::Error>> {
        self.ensure_pinned(reader);
        let Some(initial) = self.pinned_len_for(encoding) else {
            return Err(UploadSourceError::EncodingUnavailable(encoding));
        };
        let current = reader.byte_len(encoding);
        if current != Some(initial) {
            return Err(UploadSourceError::ChangedLength {
                initial,
                observed: current.unwrap_or(0),
            });
        }
        Ok(initial)
    }

    fn read_checked<R: RandomAccessBytes>(
        &mut self,
        reader: &mut R,
        offset: u32,
        chunk_len: usize,
        out: &mut [u8],
    ) -> Result<u32, UploadSourceError<R::Error>> {
        let total = self.verify_stable_len(reader, self.active_encoding)?;
        if out.len() < chunk_len {
            return Err(UploadSourceError::OutputTooSmall);
        }
        let Ok(len_u32) = u32::try_from(chunk_len) else {
            return Err(UploadSourceError::OutputTooSmall);
        };
        let Some(end) = offset.checked_add(len_u32) else {
            return Err(UploadSourceError::OutOfBounds {
                offset,
                len: len_u32,
                total,
            });
        };
        if end > total {
            return Err(UploadSourceError::OutOfBounds {
                offset,
                len: len_u32,
                total,
            });
        }
        let actual = reader
            .read_at(self.active_encoding, offset, &mut out[..chunk_len])
            .map_err(UploadSourceError::Source)?;
        if actual != chunk_len {
            return Err(UploadSourceError::ShortRead {
                expected: len_u32,
                actual: u32::try_from(actual).unwrap_or(u32::MAX),
            });
        }
        Ok(total)
    }

    /// Bind per-call optional raw and prepared compressed slices without copying payload bytes.
    pub fn bind_slices<'a>(
        &'a mut self,
        raw: Option<&'a [u8]>,
        compressed: Option<&'a [u8]>,
    ) -> BoundRandomAccessSource<'a, SliceRandomAccess<'a>> {
        let reader = SliceRandomAccess { raw, compressed };
        self.ensure_pinned(&reader);
        BoundRandomAccessSource {
            reader,
            state: self,
        }
    }
}

/// Owned random-access source pairing a reader `R` (such as SPI flash or [`SliceRandomAccess`])
/// with [`RandomAccessSourceState`].
#[derive(Clone, Debug)]
pub struct RandomAccessUploadSource<R> {
    reader: R,
    state: RandomAccessSourceState,
}

impl<R: RandomAccessBytes> RandomAccessUploadSource<R> {
    pub fn new(reader: R) -> Self {
        let mut state = RandomAccessSourceState::new();
        state.ensure_pinned(&reader);
        Self { reader, state }
    }

    pub fn with_replay_capacity(reader: R, replay_cap: u8) -> Self {
        let mut state = RandomAccessSourceState::with_replay_capacity(replay_cap);
        state.ensure_pinned(&reader);
        Self { reader, state }
    }

    pub const fn reader(&self) -> &R {
        &self.reader
    }

    pub fn reader_mut(&mut self) -> &mut R {
        &mut self.reader
    }

    pub const fn active_encoding(&self) -> UploadEncoding {
        self.state.active_encoding()
    }

    pub const fn cursor(&self) -> u32 {
        self.state.cursor()
    }
}

/// Per-call bound random-access source borrowing `RandomAccessSourceState` for one turn.
pub struct BoundRandomAccessSource<'a, R> {
    reader: R,
    state: &'a mut RandomAccessSourceState,
}

fn impl_ra_has_encoding<R: RandomAccessBytes>(
    reader: &R,
    state: &RandomAccessSourceState,
    encoding: UploadEncoding,
) -> bool {
    if state.initialized {
        state.pinned_len_for(encoding).is_some()
    } else {
        reader.byte_len(encoding).is_some()
    }
}

fn impl_ra_declared_len<R: RandomAccessBytes>(
    reader: &R,
    state: &RandomAccessSourceState,
    encoding: UploadEncoding,
) -> Option<u32> {
    if state.initialized {
        state.pinned_len_for(encoding)
    } else {
        reader.byte_len(encoding)
    }
}

fn impl_ra_select_encoding<R: RandomAccessBytes>(
    reader: &R,
    state: &mut RandomAccessSourceState,
    encoding: UploadEncoding,
) -> Result<(), UploadSourceError<R::Error>> {
    let _ = state.verify_stable_len(reader, encoding)?;
    if state.active_encoding != encoding {
        state.active_encoding = encoding;
        state.cursor = 0;
        state.clear_slots();
    }
    Ok(())
}

fn impl_ra_restart_raw_fallback<R: RandomAccessBytes>(
    reader: &R,
    state: &mut RandomAccessSourceState,
) -> Result<(), UploadSourceError<R::Error>> {
    state.ensure_pinned(reader);
    if state.pinned_raw_len.is_none() {
        return Err(UploadSourceError::RawFallbackUnsupported);
    }
    let _ = state.verify_stable_len(reader, UploadEncoding::Uncompressed)?;
    state.active_encoding = UploadEncoding::Uncompressed;
    state.cursor = 0;
    state.clear_slots();
    Ok(())
}

fn impl_ra_pull_direct<R: RandomAccessBytes>(
    reader: &mut R,
    state: &mut RandomAccessSourceState,
    max_len: usize,
    out: &mut [u8],
) -> Result<PullChunk, UploadSourceError<R::Error>> {
    let total = state.verify_stable_len(reader, state.active_encoding)?;
    if state.cursor > total {
        return Err(UploadSourceError::OutOfBounds {
            offset: state.cursor,
            len: 0,
            total,
        });
    }
    let remaining = (total - state.cursor) as usize;
    if remaining == 0 {
        return Ok(PullChunk::Eof);
    }
    let chunk_len = next_pipe_chunk_len(remaining, max_len);
    let _ = state.read_checked(reader, state.cursor, chunk_len, out)?;
    state.cursor += chunk_len as u32;
    Ok(PullChunk::Chunk {
        len: chunk_len,
        final_chunk: state.cursor == total,
    })
}

fn impl_ra_pipe_pull<R: RandomAccessBytes>(
    reader: &mut R,
    state: &mut RandomAccessSourceState,
    idx: FrameIndex,
    payload_cap: usize,
    out: &mut [u8],
) -> Result<PullChunk, UploadSourceError<R::Error>> {
    let total = state.verify_stable_len(reader, state.active_encoding)?;
    if state.cursor > total {
        return Err(UploadSourceError::OutOfBounds {
            offset: state.cursor,
            len: 0,
            total,
        });
    }
    let remaining = (total - state.cursor) as usize;
    if remaining == 0 {
        return Ok(PullChunk::Eof);
    }
    let chunk_len = next_pipe_chunk_len(remaining, payload_cap);
    if out.len() < chunk_len {
        return Err(UploadSourceError::OutputTooSmall);
    }
    let slot_idx = (idx.logical() as usize) % MAX_SACK_WINDOW;
    if let Some(slot) = state.slots[slot_idx] {
        if idx.logical().saturating_sub(slot.logical) < MAX_SACK_WINDOW as u32 {
            return Err(UploadSourceError::ReplayFull);
        }
    }
    let Some(len_nz) = u16::try_from(chunk_len).ok().and_then(NonZeroU16::new) else {
        return Err(UploadSourceError::OutputTooSmall);
    };
    let offset = state.cursor;
    let _ = state.read_checked(reader, offset, chunk_len, out)?;
    state.slots[slot_idx] = Some(RetainedRangeSlot {
        offset,
        logical: idx.logical(),
        len: len_nz,
    });
    state.slots_dirty = true;
    state.cursor += chunk_len as u32;
    Ok(PullChunk::Chunk {
        len: chunk_len,
        final_chunk: state.cursor == total,
    })
}

fn impl_ra_pipe_read_retained<R: RandomAccessBytes>(
    reader: &mut R,
    state: &mut RandomAccessSourceState,
    idx: FrameIndex,
    out: &mut [u8],
) -> Result<usize, UploadSourceError<R::Error>> {
    let slot_idx = (idx.logical() as usize) % MAX_SACK_WINDOW;
    let Some(slot) = state.slots[slot_idx] else {
        return Err(UploadSourceError::ReplayUnavailable(idx));
    };
    if slot.logical != idx.logical() {
        return Err(UploadSourceError::ReplayUnavailable(idx));
    }
    let chunk_len = usize::from(slot.len.get());
    let _ = state.read_checked(reader, slot.offset, chunk_len, out)?;
    Ok(chunk_len)
}

fn impl_ra_pipe_release(state: &mut RandomAccessSourceState, safe_bound: FrameIndex) {
    if !state.slots_dirty {
        return;
    }
    let mut any_left = false;
    let mut i = 0;
    while i < MAX_SACK_WINDOW {
        if let Some(slot) = state.slots[i] {
            if slot.logical < safe_bound.logical() {
                state.slots[i] = None;
            } else {
                any_left = true;
            }
        }
        i += 1;
    }
    state.slots_dirty = any_left;
}

impl<R: RandomAccessBytes> UploadSource for RandomAccessUploadSource<R> {
    type Error = R::Error;

    fn has_encoding(&self, encoding: UploadEncoding) -> bool {
        impl_ra_has_encoding(&self.reader, &self.state, encoding)
    }

    fn declared_len(&self, encoding: UploadEncoding) -> Option<u32> {
        impl_ra_declared_len(&self.reader, &self.state, encoding)
    }

    fn replay_capacity_frames(&self) -> u8 {
        self.state.replay_cap
    }

    fn select_encoding(
        &mut self,
        encoding: UploadEncoding,
    ) -> Result<(), UploadSourceError<Self::Error>> {
        impl_ra_select_encoding(&self.reader, &mut self.state, encoding)
    }

    fn restart_raw_fallback(&mut self) -> Result<(), UploadSourceError<Self::Error>> {
        impl_ra_restart_raw_fallback(&self.reader, &mut self.state)
    }

    fn pull_direct_chunk(
        &mut self,
        max_len: usize,
        out: &mut [u8],
    ) -> Result<PullChunk, UploadSourceError<Self::Error>> {
        impl_ra_pull_direct(&mut self.reader, &mut self.state, max_len, out)
    }

    fn pipe_pull_next(
        &mut self,
        idx: FrameIndex,
        payload_cap: usize,
        out: &mut [u8],
    ) -> Result<PullChunk, UploadSourceError<Self::Error>> {
        impl_ra_pipe_pull(&mut self.reader, &mut self.state, idx, payload_cap, out)
    }

    fn pipe_read_retained(
        &mut self,
        idx: FrameIndex,
        out: &mut [u8],
    ) -> Result<usize, UploadSourceError<Self::Error>> {
        impl_ra_pipe_read_retained(&mut self.reader, &mut self.state, idx, out)
    }

    fn pipe_release_below(&mut self, safe_bound: FrameIndex) {
        impl_ra_pipe_release(&mut self.state, safe_bound);
    }
}

impl<R: RandomAccessBytes> UploadSource for BoundRandomAccessSource<'_, R> {
    type Error = R::Error;

    fn has_encoding(&self, encoding: UploadEncoding) -> bool {
        impl_ra_has_encoding(&self.reader, self.state, encoding)
    }

    fn declared_len(&self, encoding: UploadEncoding) -> Option<u32> {
        impl_ra_declared_len(&self.reader, self.state, encoding)
    }

    fn replay_capacity_frames(&self) -> u8 {
        self.state.replay_cap
    }

    fn select_encoding(
        &mut self,
        encoding: UploadEncoding,
    ) -> Result<(), UploadSourceError<Self::Error>> {
        impl_ra_select_encoding(&self.reader, self.state, encoding)
    }

    fn restart_raw_fallback(&mut self) -> Result<(), UploadSourceError<Self::Error>> {
        impl_ra_restart_raw_fallback(&self.reader, self.state)
    }

    fn pull_direct_chunk(
        &mut self,
        max_len: usize,
        out: &mut [u8],
    ) -> Result<PullChunk, UploadSourceError<Self::Error>> {
        impl_ra_pull_direct(&mut self.reader, self.state, max_len, out)
    }

    fn pipe_pull_next(
        &mut self,
        idx: FrameIndex,
        payload_cap: usize,
        out: &mut [u8],
    ) -> Result<PullChunk, UploadSourceError<Self::Error>> {
        impl_ra_pipe_pull(&mut self.reader, self.state, idx, payload_cap, out)
    }

    fn pipe_read_retained(
        &mut self,
        idx: FrameIndex,
        out: &mut [u8],
    ) -> Result<usize, UploadSourceError<Self::Error>> {
        impl_ra_pipe_read_retained(&mut self.reader, self.state, idx, out)
    }

    fn pipe_release_below(&mut self, safe_bound: FrameIndex) {
        impl_ra_pipe_release(self.state, safe_bound);
    }
}

/// Optional raw + optional prepared-compressed byte slice pair implementing [`RandomAccessBytes`].
#[derive(Clone, Copy, Debug)]
pub struct SliceRandomAccess<'a> {
    pub raw: Option<&'a [u8]>,
    pub compressed: Option<&'a [u8]>,
}

impl RandomAccessBytes for SliceRandomAccess<'_> {
    type Error = core::convert::Infallible;

    fn byte_len(&self, encoding: UploadEncoding) -> Option<u32> {
        let slice = match encoding {
            UploadEncoding::Uncompressed => self.raw?,
            UploadEncoding::Compressed => self.compressed?,
        };
        u32::try_from(slice.len()).ok()
    }

    fn read_at(
        &mut self,
        encoding: UploadEncoding,
        offset: u32,
        out: &mut [u8],
    ) -> Result<usize, Self::Error> {
        let Some(slice) = (match encoding {
            UploadEncoding::Uncompressed => self.raw,
            UploadEncoding::Compressed => self.compressed,
        }) else {
            return Ok(0);
        };
        let start = offset as usize;
        if start >= slice.len() {
            return Ok(0);
        }
        let avail = (slice.len() - start).min(out.len());
        out[..avail].copy_from_slice(&slice[start..start + avail]);
        Ok(avail)
    }
}

/// Convenience slice-backed [`UploadSource`] supporting raw-only, prepared dual-representation
/// (compressed + raw fallback), and compressed-only (no raw fallback).
pub type SliceUploadSource<'a> = RandomAccessUploadSource<SliceRandomAccess<'a>>;

impl<'a> SliceUploadSource<'a> {
    /// Uncompressed raw slice only.
    pub fn raw(raw: &'a [u8]) -> Self {
        Self::new(SliceRandomAccess {
            raw: Some(raw),
            compressed: None,
        })
    }

    /// Prepared compressed slice paired with raw uncompressed fallback bytes.
    pub fn prepared(raw: &'a [u8], compressed: &'a [u8]) -> Self {
        Self::new(SliceRandomAccess {
            raw: Some(raw),
            compressed: Some(compressed),
        })
    }

    /// Prepared compressed slice WITHOUT raw fallback (`restart_raw_fallback` returns
    /// [`UploadSourceError::RawFallbackUnsupported`], never sending compressed bytes as raw).
    pub fn compressed_only(compressed: &'a [u8]) -> Self {
        Self::new(SliceRandomAccess {
            raw: None,
            compressed: Some(compressed),
        })
    }
}

/// Non-seekable sequential payload generator contract (`OD-114` / `OD-117`).
///
/// Requires **no** `seek` operation. On Pipe, [`SequentialUploadSource`] retains emitted
/// frames in a caller-sized [`SequentialReplayBuffer`]. On Direct compression refusal,
/// `reset_to_raw` restarts deterministic raw packing from scanline `(0, 0)` when supported
/// without seeking into a live zlib stream.
pub trait NonSeekableUploadGenerator {
    type Error;

    /// Encoding currently emitted by [`Self::pull_bytes`].
    fn active_encoding(&self) -> UploadEncoding;

    /// Whether [`Self::reset_to_raw`] can restart in [`UploadEncoding::Uncompressed`] mode.
    fn supports_raw_fallback(&self) -> bool {
        false
    }

    /// Known total byte count for `encoding`, if deterministic ahead of time (e.g. raw size).
    fn declared_len(&self, _encoding: UploadEncoding) -> Option<u32> {
        None
    }

    /// Restart from the beginning in [`UploadEncoding::Uncompressed`] mode after Direct
    /// compression refusal (called only when [`Self::supports_raw_fallback`] is `true`).
    fn reset_to_raw(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }

    /// Sequential pull of up to `out.len()` encoded bytes.
    fn pull_bytes(&mut self, out: &mut [u8]) -> Result<PullChunk, Self::Error>;
}

struct GeneratorByteAdapter<G>(G);

impl<G: NonSeekableUploadGenerator> SequentialByteSource for GeneratorByteAdapter<G> {
    type Error = G::Error;

    fn pull_bytes(&mut self, out: &mut [u8]) -> Result<PullChunk, Self::Error> {
        self.0.pull_bytes(out)
    }
}

/// Bounded sequential upload source adapting any [`NonSeekableUploadGenerator`] to both
/// `Pipe` (with `SLOTS × SLOT_CAP` caller-owned replay storage) and `Direct`.
pub struct SequentialUploadSource<
    G: NonSeekableUploadGenerator,
    const SLOTS: usize,
    const SLOT_CAP: usize,
> {
    replay: SequentialReplayBuffer<GeneratorByteAdapter<G>, SLOTS, SLOT_CAP>,
    direct_eof: bool,
}

impl<G: NonSeekableUploadGenerator, const SLOTS: usize, const SLOT_CAP: usize>
    SequentialUploadSource<G, SLOTS, SLOT_CAP>
{
    pub const fn new(generator: G) -> Self {
        Self {
            replay: SequentialReplayBuffer::new(GeneratorByteAdapter(generator)),
            direct_eof: false,
        }
    }

    pub fn inner(&self) -> &G {
        &self.replay.inner().0
    }

    pub fn inner_mut(&mut self) -> &mut G {
        &mut self.replay.inner_mut().0
    }
}

impl<G: NonSeekableUploadGenerator, const SLOTS: usize, const SLOT_CAP: usize> UploadSource
    for SequentialUploadSource<G, SLOTS, SLOT_CAP>
{
    type Error = G::Error;

    fn has_encoding(&self, encoding: UploadEncoding) -> bool {
        let g = self.inner();
        g.active_encoding() == encoding
            || (encoding == UploadEncoding::Uncompressed && g.supports_raw_fallback())
    }

    fn declared_len(&self, encoding: UploadEncoding) -> Option<u32> {
        self.inner().declared_len(encoding)
    }

    fn replay_capacity_frames(&self) -> u8 {
        self.replay.replay_capacity_frames()
    }

    fn select_encoding(
        &mut self,
        encoding: UploadEncoding,
    ) -> Result<(), UploadSourceError<Self::Error>> {
        if self.inner().active_encoding() == encoding {
            return Ok(());
        }
        if encoding == UploadEncoding::Uncompressed && self.inner().supports_raw_fallback() {
            return self.restart_raw_fallback();
        }
        Err(UploadSourceError::EncodingUnavailable(encoding))
    }

    fn restart_raw_fallback(&mut self) -> Result<(), UploadSourceError<Self::Error>> {
        if !self.inner().supports_raw_fallback() {
            return Err(UploadSourceError::RawFallbackUnsupported);
        }
        self.inner_mut()
            .reset_to_raw()
            .map_err(UploadSourceError::Source)?;
        if self.inner().active_encoding() != UploadEncoding::Uncompressed {
            return Err(UploadSourceError::RawFallbackUnsupported);
        }
        self.direct_eof = false;
        self.replay
            .release_below(FrameIndex::from_logical(u32::MAX));
        Ok(())
    }

    fn pull_direct_chunk(
        &mut self,
        max_len: usize,
        out: &mut [u8],
    ) -> Result<PullChunk, UploadSourceError<Self::Error>> {
        if self.direct_eof {
            return Ok(PullChunk::Eof);
        }
        if max_len == 0 || out.is_empty() {
            return Err(UploadSourceError::OutputTooSmall);
        }
        let cap = max_len.min(out.len());
        let pulled = self
            .inner_mut()
            .pull_bytes(&mut out[..cap])
            .map_err(UploadSourceError::Source)?;
        if matches!(
            pulled,
            PullChunk::Chunk {
                final_chunk: true,
                ..
            } | PullChunk::Eof
        ) {
            self.direct_eof = true;
        }
        Ok(pulled)
    }

    fn pipe_pull_next(
        &mut self,
        idx: FrameIndex,
        payload_cap: usize,
        out: &mut [u8],
    ) -> Result<PullChunk, UploadSourceError<Self::Error>> {
        self.replay
            .pull_next(idx, payload_cap, out)
            .map_err(|err| match err {
                PipeSourceError::OutputTooSmall => UploadSourceError::OutputTooSmall,
                PipeSourceError::ReplayFull => UploadSourceError::ReplayFull,
                PipeSourceError::ReplayUnavailable(i) => UploadSourceError::ReplayUnavailable(i),
                PipeSourceError::Source(e) => UploadSourceError::Source(e),
            })
    }

    fn pipe_read_retained(
        &mut self,
        idx: FrameIndex,
        out: &mut [u8],
    ) -> Result<usize, UploadSourceError<Self::Error>> {
        self.replay
            .read_retained(idx, out)
            .map_err(|err| match err {
                PipeSourceError::OutputTooSmall => UploadSourceError::OutputTooSmall,
                PipeSourceError::ReplayFull => UploadSourceError::ReplayFull,
                PipeSourceError::ReplayUnavailable(i) => UploadSourceError::ReplayUnavailable(i),
                PipeSourceError::Source(e) => UploadSourceError::Source(e),
            })
    }

    fn pipe_release_below(&mut self, safe_bound: FrameIndex) {
        self.replay.release_below(safe_bound);
    }
}
