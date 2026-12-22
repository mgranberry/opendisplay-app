//! Feature-gated zlib inflater adapter owned exclusively by
//! [`crate::transfer_mux::TransferMux`].
//!
//! Selects at compile time between `zlib-rs` (heap-backed full window),
//! `BoundedZlibInflater` (allocation-free bounded window), and `NoInflater`
//! (zero-sized no-op). Under `cfg(kani)` without compression features, a tiny
//! stateful probe tracks `begin`/`reset` transitions so CBMC detects any
//! premature `inflater.reset()` call without pulling an LZ77 ring buffer into
//! symbolic execution.

use od_proto::direct_receiver::{DirectInflater, InflateChunkResult, InflateError};

#[cfg(all(feature = "bounded-inflate", not(feature = "zlib-rs")))]
use od_proto::inflate::BoundedZlibInflater;

#[cfg(all(not(any(feature = "bounded-inflate", feature = "zlib-rs")), not(kani)))]
use od_proto::direct_receiver::NoInflater;

#[cfg(feature = "zlib-rs")]
#[derive(Default)]
struct ZlibRsInflater {
    state: Option<alloc::boxed::Box<zlib_rs::Inflate>>,
    expected: u32,
    emitted: u32,
    stream_end: bool,
}

#[cfg(feature = "zlib-rs")]
impl ZlibRsInflater {
    const fn is_active(&self) -> bool {
        self.expected > 0
    }
}

#[cfg(feature = "zlib-rs")]
impl DirectInflater for ZlibRsInflater {
    fn begin(&mut self, expected_uncompressed: u32) -> Result<(), InflateError> {
        self.state = Some(alloc::boxed::Box::new(zlib_rs::Inflate::new(true, 15)));
        self.expected = expected_uncompressed;
        self.emitted = 0;
        self.stream_end = false;
        Ok(())
    }

    fn push(
        &mut self,
        compressed: &[u8],
        on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), InflateError>,
    ) -> Result<u32, InflateError> {
        let Some(inflater) = self.state.as_mut() else {
            return Err(InflateError::CorruptStream);
        };
        if self.stream_end {
            return if compressed.is_empty() {
                Ok(0)
            } else {
                Err(InflateError::CorruptStream)
            };
        }
        let mut input = compressed;
        let mut produced = 0u32;
        let mut out = [0u8; 256];
        loop {
            let before_in = inflater.total_in();
            let before_out = inflater.total_out();
            let status = inflater
                .decompress(input, &mut out, zlib_rs::InflateFlush::NoFlush)
                .map_err(|_| InflateError::CorruptStream)?;
            let consumed = (inflater.total_in() - before_in) as usize;
            let written = (inflater.total_out() - before_out) as usize;
            input = &input[consumed..];
            if written > 0 {
                let written_u32 =
                    u32::try_from(written).map_err(|_| InflateError::OutputOverflow)?;
                let next_emitted = self
                    .emitted
                    .checked_add(written_u32)
                    .ok_or(InflateError::OutputOverflow)?;
                if next_emitted > self.expected {
                    return Err(InflateError::OutputOverflow);
                }
                self.emitted = next_emitted;
                produced = produced
                    .checked_add(written_u32)
                    .ok_or(InflateError::OutputOverflow)?;
                on_chunk(&out[..written])?;
            }
            if status == zlib_rs::Status::StreamEnd {
                self.stream_end = true;
                if !input.is_empty() {
                    return Err(InflateError::CorruptStream);
                }
                break;
            }
            if input.is_empty() && written < out.len() {
                break;
            }
            if consumed == 0 && written == 0 {
                break;
            }
        }
        Ok(produced)
    }

    fn push_chunk(
        &mut self,
        compressed: &[u8],
        out: &mut [u8],
    ) -> Result<InflateChunkResult, InflateError> {
        let Some(inflater) = self.state.as_mut() else {
            return Err(InflateError::CorruptStream);
        };
        if out.is_empty() {
            return Err(InflateError::OutputOverflow);
        }
        if self.stream_end {
            return if compressed.is_empty() {
                Ok(InflateChunkResult {
                    consumed: 0,
                    produced: 0,
                })
            } else {
                Err(InflateError::CorruptStream)
            };
        }
        if compressed.is_empty() {
            return Ok(InflateChunkResult {
                consumed: 0,
                produced: 0,
            });
        }
        let before_in = inflater.total_in();
        let before_out = inflater.total_out();
        let status = inflater
            .decompress(compressed, out, zlib_rs::InflateFlush::NoFlush)
            .map_err(|_| InflateError::CorruptStream)?;
        let consumed = (inflater.total_in() - before_in) as usize;
        let produced = (inflater.total_out() - before_out) as usize;
        if produced > 0 {
            let written_u32 = u32::try_from(produced).map_err(|_| InflateError::OutputOverflow)?;
            let next_emitted = self
                .emitted
                .checked_add(written_u32)
                .ok_or(InflateError::OutputOverflow)?;
            if next_emitted > self.expected {
                return Err(InflateError::OutputOverflow);
            }
            self.emitted = next_emitted;
        }
        if status == zlib_rs::Status::StreamEnd {
            self.stream_end = true;
            if consumed < compressed.len() {
                return Err(InflateError::CorruptStream);
            }
        }
        Ok(InflateChunkResult { consumed, produced })
    }

    fn finish(
        &mut self,
        on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), InflateError>,
    ) -> Result<u32, InflateError> {
        let Some(inflater) = self.state.as_mut() else {
            return Err(InflateError::CorruptStream);
        };
        let mut produced = 0u32;
        if !self.stream_end {
            let mut out = [0u8; 256];
            loop {
                let before_out = inflater.total_out();
                let status = inflater
                    .decompress(&[], &mut out, zlib_rs::InflateFlush::Finish)
                    .map_err(|_| InflateError::CorruptStream)?;
                let written = (inflater.total_out() - before_out) as usize;
                if written > 0 {
                    let written_u32 =
                        u32::try_from(written).map_err(|_| InflateError::OutputOverflow)?;
                    let next_emitted = self
                        .emitted
                        .checked_add(written_u32)
                        .ok_or(InflateError::OutputOverflow)?;
                    if next_emitted > self.expected {
                        return Err(InflateError::OutputOverflow);
                    }
                    self.emitted = next_emitted;
                    produced = produced
                        .checked_add(written_u32)
                        .ok_or(InflateError::OutputOverflow)?;
                    on_chunk(&out[..written])?;
                }
                if status == zlib_rs::Status::StreamEnd {
                    self.stream_end = true;
                    break;
                }
                if written == 0 {
                    return Err(InflateError::CorruptStream);
                }
            }
        }
        if !self.stream_end || self.emitted != self.expected {
            return Err(InflateError::CorruptStream);
        }
        Ok(produced)
    }

    fn finish_chunk(&mut self, out: &mut [u8]) -> Result<usize, InflateError> {
        let Some(inflater) = self.state.as_mut() else {
            return Err(InflateError::CorruptStream);
        };
        if self.stream_end {
            return if self.emitted == self.expected {
                Ok(0)
            } else {
                Err(InflateError::CorruptStream)
            };
        }
        if out.is_empty() {
            return Err(InflateError::OutputOverflow);
        }
        let before_out = inflater.total_out();
        let status = inflater
            .decompress(&[], out, zlib_rs::InflateFlush::Finish)
            .map_err(|_| InflateError::CorruptStream)?;
        let written = (inflater.total_out() - before_out) as usize;
        if written > 0 {
            let written_u32 = u32::try_from(written).map_err(|_| InflateError::OutputOverflow)?;
            let next_emitted = self
                .emitted
                .checked_add(written_u32)
                .ok_or(InflateError::OutputOverflow)?;
            if next_emitted > self.expected {
                return Err(InflateError::OutputOverflow);
            }
            self.emitted = next_emitted;
        }
        if status == zlib_rs::Status::StreamEnd {
            self.stream_end = true;
            if written == 0 && self.emitted != self.expected {
                return Err(InflateError::CorruptStream);
            }
        } else if written == 0 {
            return Err(InflateError::CorruptStream);
        }
        Ok(written)
    }

    fn reset(&mut self) {
        self.state = None;
        self.expected = 0;
        self.emitted = 0;
        self.stream_end = false;
    }
}

/// Lightweight stateful probe used only under `cfg(kani)` when compression
/// features are disabled so CBMC observes `begin()`/`reset()` mutations on
/// `TransferMux`'s inflater without pulling an LZ77 window into symex.
#[cfg(all(kani, not(any(feature = "bounded-inflate", feature = "zlib-rs"))))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct KaniInflaterProbe {
    pub(crate) active: bool,
    pub(crate) expected: u32,
    pub(crate) reset_count: u8,
}

#[cfg(all(kani, not(any(feature = "bounded-inflate", feature = "zlib-rs"))))]
impl DirectInflater for KaniInflaterProbe {
    fn begin(&mut self, expected_uncompressed: u32) -> Result<(), InflateError> {
        self.active = true;
        self.expected = expected_uncompressed;
        Ok(())
    }

    fn push(
        &mut self,
        _compressed: &[u8],
        _on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), InflateError>,
    ) -> Result<u32, InflateError> {
        Err(InflateError::CorruptStream)
    }

    fn finish(
        &mut self,
        _on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), InflateError>,
    ) -> Result<u32, InflateError> {
        Err(InflateError::CorruptStream)
    }

    fn reset(&mut self) {
        self.active = false;
        self.expected = 0;
        self.reset_count = self.reset_count.wrapping_add(1);
    }
}

/// Unified zero-cost inflater wrapper owned by [`crate::transfer_mux::TransferMux`].
pub(crate) struct DeviceInflater {
    #[cfg(feature = "zlib-rs")]
    inner: ZlibRsInflater,
    #[cfg(all(feature = "bounded-inflate", not(feature = "zlib-rs")))]
    inner: BoundedZlibInflater,
    #[cfg(all(not(any(feature = "bounded-inflate", feature = "zlib-rs")), not(kani)))]
    inner: NoInflater,
    #[cfg(all(kani, not(any(feature = "bounded-inflate", feature = "zlib-rs"))))]
    inner: KaniInflaterProbe,
}

impl DeviceInflater {
    pub(crate) fn new() -> Self {
        Self {
            #[cfg(feature = "zlib-rs")]
            inner: ZlibRsInflater::default(),
            #[cfg(all(feature = "bounded-inflate", not(feature = "zlib-rs")))]
            inner: BoundedZlibInflater::new(),
            #[cfg(all(not(any(feature = "bounded-inflate", feature = "zlib-rs")), not(kani)))]
            inner: NoInflater,
            #[cfg(all(kani, not(any(feature = "bounded-inflate", feature = "zlib-rs"))))]
            inner: KaniInflaterProbe::default(),
        }
    }

    pub(crate) fn is_active(&self) -> bool {
        #[cfg(feature = "zlib-rs")]
        {
            self.inner.is_active()
        }
        #[cfg(all(feature = "bounded-inflate", not(feature = "zlib-rs")))]
        {
            self.inner.is_active()
        }
        #[cfg(all(not(any(feature = "bounded-inflate", feature = "zlib-rs")), not(kani)))]
        {
            false
        }
        #[cfg(all(kani, not(any(feature = "bounded-inflate", feature = "zlib-rs"))))]
        {
            self.inner.active
        }
    }

    #[cfg(all(kani, not(any(feature = "bounded-inflate", feature = "zlib-rs"))))]
    pub(crate) fn kani_seed(&mut self, active: bool, expected: u32) {
        self.inner = KaniInflaterProbe {
            active,
            expected,
            reset_count: 0,
        };
    }

    #[cfg(all(kani, not(any(feature = "bounded-inflate", feature = "zlib-rs"))))]
    pub(crate) fn kani_snapshot(&self) -> KaniInflaterProbe {
        self.inner
    }
}

impl DirectInflater for DeviceInflater {
    fn begin(&mut self, expected_uncompressed: u32) -> Result<(), InflateError> {
        self.inner.begin(expected_uncompressed)
    }

    fn push(
        &mut self,
        compressed: &[u8],
        on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), InflateError>,
    ) -> Result<u32, InflateError> {
        self.inner.push(compressed, on_chunk)
    }

    fn push_chunk(
        &mut self,
        compressed: &[u8],
        out: &mut [u8],
    ) -> Result<InflateChunkResult, InflateError> {
        self.inner.push_chunk(compressed, out)
    }

    fn finish(
        &mut self,
        on_chunk: &mut dyn FnMut(&[u8]) -> Result<(), InflateError>,
    ) -> Result<u32, InflateError> {
        self.inner.finish(on_chunk)
    }

    fn finish_chunk(&mut self, out: &mut [u8]) -> Result<usize, InflateError> {
        self.inner.finish_chunk(out)
    }

    fn reset(&mut self) {
        self.inner.reset();
    }
}

#[cfg(all(feature = "bounded-inflate", not(feature = "zlib-rs")))]
impl od_proto::compress::RawDeflateDecoder for DeviceInflater {
    type Error = InflateError;

    fn decode_raw(
        &mut self,
        input: &[u8],
        out: &mut [u8],
    ) -> Result<od_proto::compress::RawDeflateProgress, Self::Error> {
        self.inner.decode_raw(input, out)
    }
}
