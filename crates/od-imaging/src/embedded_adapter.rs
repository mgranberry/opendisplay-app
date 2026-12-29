//! Allocation-free `#![no_std]` embedded pull-source adapter over
//! [`od_proto::image_upload::ImageUpload`] (`OD-116` / `OD-117`).
//!
//! Wires a bounded `ScanlineSource` -> [`ScanlineUploadGenerator`] ->
//! [`SequentialUploadSource`] -> [`ImageUpload`] with caller-owned stripe/pixel
//! scratch, a bounded TX frame buffer, and explicit write-credit gating.
//! Peak RAM depends only on stripe/window/MTU constants and is independent of
//! image height.

use core::mem::size_of;

use od_proto::compress::ZlibEncoder;
use od_proto::image_upload::{
    ImageUpload, ImageUploadContext, ImageUploadFailure, ImageUploadInitError, ImageUploadRequest,
    SequentialUploadSource, UploadCompletion, UploadEventOutcome, UploadPoll, UploadProgress,
    UploadTimeoutKind, UploadTimers, UploadWait, UploadWriteToken,
};

use crate::{ScanlinePlan, ScanlineRequest, ScanlineSource, ScanlineUploadGenerator};

/// Static RAM footprint breakdown for [`EmbeddedUploadAdapter`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EmbeddedUploadFootprint {
    pub image_upload_bytes: usize,
    pub source_ring_bytes: usize,
    pub tx_buf_bytes: usize,
    pub raw_scratch_bytes: usize,
    pub pixel_scratch_bytes: usize,
    pub total_bytes: usize,
}

/// Bounded flash-like pull [`ScanlineSource`] that computes or reads pixels on
/// demand without a full-frame buffer, counting reads and optional injected
/// read failures.
pub struct FlashScanlineSource<F> {
    pixel_fn: F,
    read_calls: usize,
    max_block_pixels: usize,
    fail_on_call: Option<usize>,
}

/// Error returned by [`FlashScanlineSource`] on an injected read fault.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlashReadError {
    pub call_index: usize,
}

impl<F> FlashScanlineSource<F>
where
    F: FnMut(usize, usize) -> u8,
{
    pub const fn new(pixel_fn: F) -> Self {
        Self {
            pixel_fn,
            read_calls: 0,
            max_block_pixels: 0,
            fail_on_call: None,
        }
    }

    pub const fn with_injected_failure(pixel_fn: F, fail_on_call: usize) -> Self {
        Self {
            pixel_fn,
            read_calls: 0,
            max_block_pixels: 0,
            fail_on_call: Some(fail_on_call),
        }
    }

    pub const fn read_calls(&self) -> usize {
        self.read_calls
    }

    pub const fn max_block_pixels(&self) -> usize {
        self.max_block_pixels
    }
}

impl<F> ScanlineSource for FlashScanlineSource<F>
where
    F: FnMut(usize, usize) -> u8,
{
    type Error = FlashReadError;

    fn render_block(
        &mut self,
        plan: &ScanlinePlan,
        request: ScanlineRequest,
        pixels: &mut [u8],
    ) -> Result<(), Self::Error> {
        let call = self.read_calls;
        self.read_calls = self.read_calls.saturating_add(1);
        if self.fail_on_call == Some(call) {
            return Err(FlashReadError { call_index: call });
        }
        if pixels.len() > self.max_block_pixels {
            self.max_block_pixels = pixels.len();
        }
        let mut idx = 0usize;
        while idx < pixels.len() {
            pixels[idx] = match request.source_pixel(plan, idx) {
                Some((x, y)) => (self.pixel_fn)(x, y),
                None => 0,
            };
            idx += 1;
        }
        Ok(())
    }
}

/// One frame emitted by [`EmbeddedUploadAdapter::poll_next_frame`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdapterTxFrame {
    pub len: usize,
    pub token: UploadWriteToken,
    pub timers: UploadTimers,
    pub progress: Option<UploadProgress>,
}

/// Result of polling [`EmbeddedUploadAdapter::poll_next_frame`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdapterPoll {
    Transmit(AdapterTxFrame),
    WaitingCredits,
    Wait(UploadWait),
    Complete(UploadCompletion),
    Done,
}

/// Failure type returned by [`EmbeddedUploadAdapter`] operations.
pub type AdapterFailure<S, E> = ImageUploadFailure<
    crate::CompressedStreamError<<S as ScanlineSource>::Error, <E as ZlibEncoder>::Error>,
>;

/// Allocation-free `#![no_std]` adapter driving [`ImageUpload`] from a
/// [`ScanlineUploadGenerator`] with bounded replay slots, TX buffer, and
/// explicit write-credit gating.
pub struct EmbeddedUploadAdapter<
    'a,
    'profile,
    S: ScanlineSource,
    E: ZlibEncoder,
    const SLOTS: usize,
    const MAX_PAYLOAD: usize,
    const TX_CAP: usize,
> {
    engine: ImageUpload,
    source: SequentialUploadSource<ScanlineUploadGenerator<'a, 'profile, S, E>, SLOTS, MAX_PAYLOAD>,
    tx_buf: [u8; TX_CAP],
    max_write_credits: u8,
    in_flight_writes: u8,
}

impl<'a, 'profile, S, E, const SLOTS: usize, const MAX_PAYLOAD: usize, const TX_CAP: usize>
    EmbeddedUploadAdapter<'a, 'profile, S, E, SLOTS, MAX_PAYLOAD, TX_CAP>
where
    S: ScanlineSource,
    E: ZlibEncoder,
{
    pub fn new(
        request: ImageUploadRequest,
        context: ImageUploadContext,
        generator: ScanlineUploadGenerator<'a, 'profile, S, E>,
        max_write_credits: u8,
    ) -> Result<Self, ImageUploadInitError> {
        let engine = ImageUpload::new(request, context)?;
        Ok(Self {
            engine,
            source: SequentialUploadSource::new(generator),
            tx_buf: [0u8; TX_CAP],
            max_write_credits: max_write_credits.max(1),
            in_flight_writes: 0,
        })
    }

    /// Exact static RAM footprint of this adapter plus caller-provided scratch slices.
    pub const fn footprint(
        raw_scratch_bytes: usize,
        pixel_scratch_bytes: usize,
    ) -> EmbeddedUploadFootprint {
        let image_upload_bytes = size_of::<ImageUpload>();
        let source_ring_bytes = size_of::<
            SequentialUploadSource<ScanlineUploadGenerator<'a, 'profile, S, E>, SLOTS, MAX_PAYLOAD>,
        >();
        let tx_buf_bytes = TX_CAP;
        let total_bytes = image_upload_bytes
            + source_ring_bytes
            + tx_buf_bytes
            + raw_scratch_bytes
            + pixel_scratch_bytes;
        EmbeddedUploadFootprint {
            image_upload_bytes,
            source_ring_bytes,
            tx_buf_bytes,
            raw_scratch_bytes,
            pixel_scratch_bytes,
            total_bytes,
        }
    }

    pub const fn in_flight_writes(&self) -> u8 {
        self.in_flight_writes
    }

    pub const fn available_credits(&self) -> u8 {
        self.max_write_credits.saturating_sub(self.in_flight_writes)
    }

    pub fn is_outcome_uncertain(&self) -> bool {
        self.engine.is_outcome_uncertain()
    }

    pub fn tx_frame(&self, len: usize) -> &[u8] {
        &self.tx_buf[..len]
    }

    pub fn source(
        &self,
    ) -> &SequentialUploadSource<ScanlineUploadGenerator<'a, 'profile, S, E>, SLOTS, MAX_PAYLOAD>
    {
        &self.source
    }

    pub fn poll_next_frame(&mut self) -> Result<AdapterPoll, AdapterFailure<S, E>> {
        if !self.engine.is_terminal() && self.in_flight_writes >= self.max_write_credits {
            return Ok(AdapterPoll::WaitingCredits);
        }
        match self
            .engine
            .poll_transmit(&mut self.source, &mut self.tx_buf)?
        {
            UploadPoll::Transmit {
                len,
                token,
                timers,
                progress,
            } => {
                self.in_flight_writes = self.in_flight_writes.saturating_add(1);
                Ok(AdapterPoll::Transmit(AdapterTxFrame {
                    len,
                    token,
                    timers,
                    progress,
                }))
            }
            UploadPoll::Wait(timers) => Ok(AdapterPoll::Wait(timers)),
            UploadPoll::Complete(completion) => Ok(AdapterPoll::Complete(completion)),
            UploadPoll::Done => Ok(AdapterPoll::Done),
        }
    }

    pub fn on_write_completed(&mut self, token: UploadWriteToken) -> UploadEventOutcome {
        let outcome = self.engine.on_write_completed(token, &mut self.source);
        if outcome.matched {
            self.in_flight_writes -= 1;
        }
        outcome
    }

    pub fn on_notification(
        &mut self,
        frame: &[u8],
    ) -> Result<UploadEventOutcome, AdapterFailure<S, E>> {
        self.engine.on_notification(frame, &mut self.source)
    }

    pub fn on_ack_timeout(&mut self) -> Result<UploadTimers, AdapterFailure<S, E>> {
        self.engine.on_ack_timeout()
    }

    pub fn on_phase_timeout(
        &mut self,
        kind: UploadTimeoutKind,
    ) -> Result<(), AdapterFailure<S, E>> {
        self.engine.on_phase_timeout(kind)
    }

    pub fn cancel(&mut self) -> (bool, UploadTimers) {
        self.engine.cancel()
    }

    pub fn on_disconnect(&mut self) -> AdapterFailure<S, E> {
        self.engine.on_transport_failure()
    }
}
