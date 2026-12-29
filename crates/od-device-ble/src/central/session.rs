//! Allocation-free `#![no_std]` central protocol session (`OD-105`).
//!
//! Drives `od_proto::config_read::ConfigReader` and `od_proto::image_upload::ImageUpload`
//! over any [`CentralLink`] with bounded TX/RX buffers, explicit write-credit gating,
//! phase/ACK/refresh deadlines, and fail-closed disconnect cleanup.

use crate::central::link::{CentralLink, CentralTimeouts, TryNotification};
use crate::CHARACTERISTIC_CAPACITY;
use embassy_time::{with_timeout, Duration, Instant};
use od_proto::config_read::{ConfigReaderStorage, ReadError, ReadProgress};
use od_proto::generated::wire_constants::CMD_CONFIG_READ;
use od_proto::image_upload::{
    EarlyNotificationBuffer, ImageUpload, ImageUploadContext, ImageUploadFailure,
    ImageUploadInitError, ImageUploadRequest, PhaseTimerEffect, UploadCompletion, UploadPoll,
    UploadSource, UploadTimeoutKind, UploadTimers,
};
use od_proto::pipe_sender::AckTimerEffect;

/// Maximum duplicate `CMD_READ_CONFIG` chunks tolerated before aborting the read.
pub const MAX_CONFIG_READ_DUPLICATES: usize = 32;

/// Maximum already-queued notifications drained between consecutive upload writes.
const MAX_DRAIN_PER_WRITE: usize = 32;

/// Error returned by control/config operations on [`CentralSession`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CentralError<E> {
    Link(E),
    Disconnected,
    Timeout,
    DuplicateLimitExceeded,
    ConfigRead(ReadError),
    PayloadTooLarge { len: usize, cap: usize },
}

/// Error returned by [`CentralSession::upload_image`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CentralUploadError<E, S> {
    Init(ImageUploadInitError),
    Upload(ImageUploadFailure<S>),
    Link(E),
    WriteTimeout,
    PayloadTooLarge { len: usize, cap: usize },
}

/// Stateful central session over a single connected OpenDisplay `0x2446` link.
pub struct CentralSession<L: CentralLink> {
    link: L,
    timeouts: CentralTimeouts,
    max_write_credits: u8,
}

impl<L: CentralLink> CentralSession<L> {
    pub fn new(link: L, timeouts: CentralTimeouts, max_write_credits: u8) -> Self {
        Self {
            link,
            timeouts,
            max_write_credits: max_write_credits.max(1),
        }
    }

    pub fn link(&self) -> &L {
        &self.link
    }

    pub fn link_mut(&mut self) -> &mut L {
        &mut self.link
    }

    pub fn into_link(self) -> L {
        self.link
    }

    pub fn max_payload(&self) -> usize {
        self.link.max_payload()
    }

    pub const fn max_write_credits(&self) -> u8 {
        self.max_write_credits
    }

    /// Read the tag's full configuration via `CMD_READ_CONFIG` (`0x0040`) into
    /// caller-owned [`ConfigReaderStorage`].
    ///
    /// Returns `Ok(Some(bytes))` borrowing the validated, in-order configuration
    /// payload directly from `storage`, or `Ok(None)` when the tag reports no
    /// persisted config (`ReadProgress::NoConfig`).
    pub async fn read_config<'a, const CAP: usize, const SLOTS: usize>(
        &mut self,
        storage: &'a mut ConfigReaderStorage<CAP, SLOTS>,
    ) -> Result<Option<&'a [u8]>, CentralError<L::Error>> {
        let read_config_frame = (CMD_CONFIG_READ as u16).to_be_bytes();
        let cap = self.link.max_payload();
        if read_config_frame.len() > cap {
            return Err(CentralError::PayloadTooLarge {
                len: read_config_frame.len(),
                cap,
            });
        }

        with_timeout(
            self.timeouts.write,
            self.link.write(&read_config_frame, true),
        )
        .await
        .map_err(|_| CentralError::Timeout)?
        .map_err(CentralError::Link)?;

        let mut reader = storage.reader();
        let mut rx_buf = [0u8; CHARACTERISTIC_CAPACITY];
        let start = Instant::now();
        let overall_deadline = start + self.timeouts.config_read_total;
        let mut progress_deadline = start + self.timeouts.config_read;
        let mut duplicate_chunks = 0usize;

        loop {
            let now = Instant::now();
            let deadline = progress_deadline.min(overall_deadline);
            if now >= deadline {
                return Err(CentralError::Timeout);
            }
            let wait = deadline.saturating_duration_since(now);
            let Some(len) = with_timeout(wait, self.link.next_notification(&mut rx_buf))
                .await
                .map_err(|_| CentralError::Timeout)?
                .map_err(CentralError::Link)?
            else {
                return Err(CentralError::Disconnected);
            };

            match reader
                .push(&rx_buf[..len])
                .map_err(CentralError::ConfigRead)?
            {
                ReadProgress::Pending => {
                    progress_deadline = Instant::now() + self.timeouts.config_read;
                }
                ReadProgress::Duplicate => {
                    duplicate_chunks += 1;
                    if duplicate_chunks > MAX_CONFIG_READ_DUPLICATES {
                        return Err(CentralError::DuplicateLimitExceeded);
                    }
                }
                ReadProgress::NoConfig => return Ok(None),
                ReadProgress::Complete => {
                    let bytes = reader
                        .into_completed()
                        .ok_or(CentralError::ConfigRead(ReadError::InvalidChunk))?;
                    return Ok(Some(bytes));
                }
            }
        }
    }

    /// Run a complete Direct or Pipe image upload through confirmed display refresh
    /// using caller-owned `tx_buf` and streaming [`UploadSource`].
    pub async fn upload_image<S: UploadSource, const TX_CAP: usize>(
        &mut self,
        request: ImageUploadRequest,
        mut context: ImageUploadContext,
        source: &mut S,
        tx_buf: &mut [u8; TX_CAP],
    ) -> Result<UploadCompletion, CentralUploadError<L::Error, S::Error>> {
        context.max_in_flight_writes = context
            .max_in_flight_writes
            .min(self.max_write_credits)
            .max(1);
        let mut engine = ImageUpload::new(request, context).map_err(CentralUploadError::Init)?;
        let mut rx_buf = [0u8; CHARACTERISTIC_CAPACITY];
        let mut early_buf: EarlyNotificationBuffer<4, CHARACTERISTIC_CAPACITY> =
            EarlyNotificationBuffer::new();
        let mut deadlines = ActiveDeadlines::default();
        let max_payload = self.link.max_payload();

        loop {
            match engine
                .poll_transmit(source, tx_buf)
                .map_err(CentralUploadError::Upload)?
            {
                UploadPoll::Transmit {
                    len, token, timers, ..
                } => {
                    if len > max_payload {
                        let _: ImageUploadFailure<S::Error> = engine.on_transport_failure();
                        return Err(CentralUploadError::PayloadTooLarge {
                            len,
                            cap: max_payload,
                        });
                    }
                    deadlines.apply(timers, Instant::now(), &self.timeouts);

                    match with_timeout(self.timeouts.write, self.link.write(&tx_buf[..len], false))
                        .await
                    {
                        Ok(Ok(())) => {
                            let outcome = engine
                                .on_write_completed_buffered(token, source, &mut early_buf)
                                .map_err(CentralUploadError::Upload)?;
                            deadlines.apply(outcome.timers, Instant::now(), &self.timeouts);
                            if let Some(completion) = outcome.completed {
                                return Ok(completion);
                            }
                            for _ in 0..MAX_DRAIN_PER_WRITE {
                                match self.link.try_next_notification(&mut rx_buf) {
                                    Ok(TryNotification::Message(nlen)) => {
                                        let drained = engine
                                            .on_notification_buffered(
                                                &rx_buf[..nlen],
                                                source,
                                                &mut early_buf,
                                            )
                                            .map_err(CentralUploadError::Upload)?;
                                        deadlines.apply(
                                            drained.timers,
                                            Instant::now(),
                                            &self.timeouts,
                                        );
                                        if let Some(completion) = drained.completed {
                                            return Ok(completion);
                                        }
                                    }
                                    Ok(TryNotification::Empty) => break,
                                    Ok(TryNotification::Disconnected) => {
                                        let err = engine.on_transport_failure();
                                        return Err(CentralUploadError::Upload(err));
                                    }
                                    Err(err) => {
                                        let _: ImageUploadFailure<S::Error> =
                                            engine.on_transport_failure();
                                        return Err(CentralUploadError::Link(err));
                                    }
                                }
                            }
                        }
                        Ok(Err(err)) => {
                            let _: ImageUploadFailure<S::Error> = engine.on_transport_failure();
                            return Err(CentralUploadError::Link(err));
                        }
                        Err(_) => {
                            let _: ImageUploadFailure<S::Error> = engine.on_transport_failure();
                            return Err(CentralUploadError::WriteTimeout);
                        }
                    }
                }
                UploadPoll::Wait(_) => {
                    let now = Instant::now();
                    let (wait_dur, fired) = deadlines.next_wait(now, &self.timeouts);
                    match with_timeout(wait_dur, self.link.next_notification(&mut rx_buf)).await {
                        Ok(Ok(Some(len))) => {
                            let outcome = engine
                                .on_notification_buffered(&rx_buf[..len], source, &mut early_buf)
                                .map_err(CentralUploadError::Upload)?;
                            deadlines.apply(outcome.timers, Instant::now(), &self.timeouts);
                        }
                        Ok(Ok(None)) => {
                            let err = engine.on_transport_failure();
                            return Err(CentralUploadError::Upload(err));
                        }
                        Ok(Err(err)) => {
                            let _: ImageUploadFailure<S::Error> = engine.on_transport_failure();
                            return Err(CentralUploadError::Link(err));
                        }
                        Err(_) => match fired {
                            FiredTimer::Ack => {
                                deadlines.ack = None;
                                let timers = engine
                                    .on_ack_timeout()
                                    .map_err(CentralUploadError::Upload)?;
                                deadlines.apply(timers, Instant::now(), &self.timeouts);
                            }
                            FiredTimer::Phase(kind) => {
                                deadlines.phase = None;
                                engine
                                    .on_phase_timeout(kind)
                                    .map_err(CentralUploadError::Upload)?;
                            }
                        },
                    }
                }
                UploadPoll::Complete(completion) => return Ok(completion),
                UploadPoll::Done => {
                    let err = engine.on_transport_failure();
                    return Err(CentralUploadError::Upload(err));
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FiredTimer {
    Ack,
    Phase(UploadTimeoutKind),
}

#[derive(Default)]
struct ActiveDeadlines {
    ack: Option<Instant>,
    phase: Option<(UploadTimeoutKind, Instant)>,
}

impl ActiveDeadlines {
    fn apply(&mut self, timers: UploadTimers, now: Instant, cfg: &CentralTimeouts) {
        match timers.ack {
            AckTimerEffect::Unchanged => {}
            AckTimerEffect::ArmPto => {
                self.ack = Some(now + cfg.ack);
            }
            AckTimerEffect::ArmTailProbe => {
                self.ack = Some(now + cfg.tail_probe);
            }
            AckTimerEffect::ClampTailProbe => {
                let target = now + cfg.tail_probe;
                self.ack = Some(match self.ack {
                    Some(cur) if cur < target => cur,
                    _ => target,
                });
            }
            AckTimerEffect::Cancel => {
                self.ack = None;
            }
        }
        match timers.phase {
            PhaseTimerEffect::Unchanged => {}
            PhaseTimerEffect::RenewInactivity => {
                self.phase = Some((UploadTimeoutKind::Inactivity, now + cfg.inactivity));
            }
            PhaseTimerEffect::EnterRefresh => {
                self.phase = Some((UploadTimeoutKind::Refresh, now + cfg.refresh));
            }
            PhaseTimerEffect::CancelAll => {
                self.phase = None;
            }
        }
    }

    fn next_wait(&self, now: Instant, cfg: &CentralTimeouts) -> (Duration, FiredTimer) {
        match (self.ack, self.phase) {
            (Some(ack_at), Some((kind, phase_at))) => {
                if ack_at <= phase_at {
                    (ack_at.saturating_duration_since(now), FiredTimer::Ack)
                } else {
                    (
                        phase_at.saturating_duration_since(now),
                        FiredTimer::Phase(kind),
                    )
                }
            }
            (Some(ack_at), None) => (ack_at.saturating_duration_since(now), FiredTimer::Ack),
            (None, Some((kind, phase_at))) => (
                phase_at.saturating_duration_since(now),
                FiredTimer::Phase(kind),
            ),
            (None, None) => (
                cfg.inactivity,
                FiredTimer::Phase(UploadTimeoutKind::Inactivity),
            ),
        }
    }
}
