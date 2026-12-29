use core::num::NonZeroU32;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::future::Future;
use std::pin::{pin, Pin};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use od_proto::drive_modes::{InvalidationReason, PartialRect};
use od_proto::upload_policy::{
    plan_upload, UpdateKind, UploadBaseline, UploadEncoding, UploadPolicyError, UploadPolicyRequest,
};

use crate::coordinator::ports::{Authenticator, Storage};
use crate::coordinator::types::{
    CallerId, CallerPermissions, CoordinatorEffect, CoordinatorEvent, DeviceId, FailureReason,
    JobId, JobProgress, JobSpec, RejectReason, ResultLookup, RouteSelection, StepResult,
    SubscriptionId, TerminalOutcome, UploadImageSpec, UploadRefreshMode,
};
use crate::coordinator::{Coordinator, WakePlan};

use super::{
    map_drive_mode_error, pack_configured_drive_partial, pack_multipass_full,
    pack_two_plane_partial, patch_frame_rect, validate_frame_scheme_for_mode,
    validate_matching_frame, ConfirmedBaseline, DisplayBaselineIdentity, EtagSource, IndexedFrame,
    MultipassEncoding, OsRandomEtagSource, UpdateError, UpdateEvent, UpdateEventKind, UpdateJob,
    UpdateOptions, UpdateOutcome, UpdateRunId, UpdateSource,
};

const MAX_COMMAND_QUEUE: usize = 64;
const MAX_PENDING_SUBMISSIONS: usize = 16;
const MAX_EVENTS: usize = 256;
const MAX_COMPLETED_CACHE: usize = 64;
const MAX_CANCELLED_REQUESTS: usize = 64;

static NEXT_DISPLAY_SESSION_ID: AtomicU64 = AtomicU64::new(1);

/// Runtime-agnostic async transport bridge driven by [`DisplayDriver`].
pub trait AsyncTransport {
    /// Dispatches emitted coordinator effects (`Connect`, `Transmit`, `Disconnect`, ...).
    fn dispatch(
        &mut self,
        effects: Vec<CoordinatorEffect>,
        now_ms: u64,
    ) -> impl Future<Output = ()>;

    /// Awaits the next incoming transport event, or `None` if the transport closed.
    fn next_event(&mut self) -> impl Future<Output = Option<CoordinatorEvent>>;
}

/// Runtime-agnostic monotonic clock and deadline timer for [`DisplayDriver`].
pub trait AsyncClock {
    /// Current monotonic timestamp in milliseconds.
    fn now_ms(&self) -> u64;

    /// Sleeps until `deadline_ms` (or returns immediately if `now_ms() >= deadline_ms`).
    fn sleep_until(&mut self, deadline_ms: u64) -> impl Future<Output = ()>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueueSendError {
    Closed,
    Full,
}

enum QueueItem<T> {
    Signal,
    Item(T),
}

struct AsyncQueueState<T> {
    items: VecDeque<T>,
    signal: bool,
    waker: Option<Waker>,
    senders: usize,
    receiver_dropped: bool,
    max_len: usize,
}

struct AsyncQueueSender<T> {
    state: Arc<Mutex<AsyncQueueState<T>>>,
}

impl<T> Clone for AsyncQueueSender<T> {
    fn clone(&self) -> Self {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.senders += 1;
        Self {
            state: Arc::clone(&self.state),
        }
    }
}

impl<T> Drop for AsyncQueueSender<T> {
    fn drop(&mut self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.senders = guard.senders.saturating_sub(1);
        if guard.senders == 0 {
            if let Some(w) = guard.waker.take() {
                w.wake();
            }
        }
    }
}

impl<T> AsyncQueueSender<T> {
    fn send(&self, item: T) -> Result<(), QueueSendError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.receiver_dropped {
            return Err(QueueSendError::Closed);
        }
        if guard.items.len() >= guard.max_len {
            return Err(QueueSendError::Full);
        }
        guard.items.push_back(item);
        if let Some(w) = guard.waker.take() {
            w.wake();
        }
        Ok(())
    }

    fn send_signal(&self) -> Result<(), QueueSendError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.receiver_dropped {
            return Err(QueueSendError::Closed);
        }
        guard.signal = true;
        if let Some(w) = guard.waker.take() {
            w.wake();
        }
        Ok(())
    }
}

struct AsyncQueueReceiver<T> {
    state: Arc<Mutex<AsyncQueueState<T>>>,
}

impl<T> Drop for AsyncQueueReceiver<T> {
    fn drop(&mut self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.receiver_dropped = true;
        guard.items.clear();
        guard.signal = false;
        guard.waker = None;
    }
}

impl<T> AsyncQueueReceiver<T> {
    fn is_closed(&self) -> bool {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.senders == 0 && guard.items.is_empty() && !guard.signal
    }

    fn take_signal(&self) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        core::mem::take(&mut guard.signal)
    }

    async fn recv_or_signal(&mut self) -> Option<QueueItem<T>> {
        std::future::poll_fn(|cx| {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if core::mem::take(&mut guard.signal) {
                return Poll::Ready(Some(QueueItem::Signal));
            }
            if let Some(item) = guard.items.pop_front() {
                return Poll::Ready(Some(QueueItem::Item(item)));
            }
            if guard.senders == 0 {
                return Poll::Ready(None);
            }
            guard.waker = Some(cx.waker().clone());
            Poll::Pending
        })
        .await
    }
}

fn async_queue<T>(max_len: usize) -> (AsyncQueueSender<T>, AsyncQueueReceiver<T>) {
    let state = Arc::new(Mutex::new(AsyncQueueState {
        items: VecDeque::new(),
        signal: false,
        waker: None,
        senders: 1,
        receiver_dropped: false,
        max_len,
    }));
    (
        AsyncQueueSender {
            state: Arc::clone(&state),
        },
        AsyncQueueReceiver { state },
    )
}

struct OneshotState<T> {
    value: Option<T>,
    waker: Option<Waker>,
    closed: bool,
    receiver_dropped: bool,
}

struct OneshotSender<T> {
    state: Arc<Mutex<OneshotState<T>>>,
}

impl<T> OneshotSender<T> {
    fn is_closed(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .receiver_dropped
    }

    fn send(self, value: T) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.receiver_dropped {
            guard.value = Some(value);
            if let Some(w) = guard.waker.take() {
                w.wake();
            }
        }
    }
}

impl<T> Drop for OneshotSender<T> {
    fn drop(&mut self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.closed = true;
        if let Some(w) = guard.waker.take() {
            w.wake();
        }
    }
}

struct OneshotReceiver<T> {
    state: Arc<Mutex<OneshotState<T>>>,
}

impl<T> Drop for OneshotReceiver<T> {
    fn drop(&mut self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.receiver_dropped = true;
        guard.waker = None;
    }
}

impl<T> Future for OneshotReceiver<T> {
    type Output = Option<T>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(value) = guard.value.take() {
            return Poll::Ready(Some(value));
        }
        if guard.closed {
            return Poll::Ready(None);
        }
        guard.waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

fn oneshot<T>() -> (OneshotSender<T>, OneshotReceiver<T>) {
    let state = Arc::new(Mutex::new(OneshotState {
        value: None,
        waker: None,
        closed: false,
        receiver_dropped: false,
    }));
    (
        OneshotSender {
            state: Arc::clone(&state),
        },
        OneshotReceiver { state },
    )
}

enum Select3<A, B, C> {
    First(A),
    Second(B),
    Third(C),
}

async fn select3<A, B, C, FA, FB, FC>(
    fut_a: FA,
    fut_b: Option<FB>,
    fut_c: Option<FC>,
) -> Select3<A, B, C>
where
    FA: Future<Output = A>,
    FB: Future<Output = B>,
    FC: Future<Output = C>,
{
    let mut fut_a = pin!(fut_a);
    let mut fut_b = pin!(fut_b);
    let mut fut_c = pin!(fut_c);
    std::future::poll_fn(|cx| {
        if let Poll::Ready(a) = fut_a.as_mut().poll(cx) {
            return Poll::Ready(Select3::First(a));
        }
        if let Some(fb) = fut_b.as_mut().as_pin_mut() {
            if let Poll::Ready(b) = fb.poll(cx) {
                return Poll::Ready(Select3::Second(b));
            }
        }
        if let Some(fc) = fut_c.as_mut().as_pin_mut() {
            if let Poll::Ready(c) = fc.poll(cx) {
                return Poll::Ready(Select3::Third(c));
            }
        }
        Poll::Pending
    })
    .await
}

struct PreparedSource {
    width: u16,
    height: u16,
    partial_rect: Option<PartialRect>,
    requested_rects: Option<Vec<PartialRect>>,
    is_unchanged: bool,
    before: Option<IndexedFrame>,
    after: IndexedFrame,
    multipass: Option<MultipassEncoding>,
}

impl PreparedSource {
    fn from_source<Src: UpdateSource>(source: &Src) -> Self {
        Self {
            width: source.width(),
            height: source.height(),
            partial_rect: source.partial_rect(),
            requested_rects: source.requested_rects().map(|r| r.to_vec()),
            is_unchanged: source.is_unchanged(),
            before: source.before_frame().cloned(),
            after: source.after_frame().clone(),
            multipass: source.multipass_encoding().cloned(),
        }
    }

    fn effective_partial_rect(
        &self,
        partial_requires_full_frame: bool,
        has_full_frame_hold_baseline: bool,
    ) -> Option<PartialRect> {
        if self.is_unchanged {
            return self.partial_rect;
        }
        let full = (self.width > 0 && self.height > 0).then_some(PartialRect {
            x: 0,
            y: 0,
            w: self.width,
            h: self.height,
        });
        match self.partial_rect {
            // FullFrame source submitted with UpdateKind::Partial -> full-frame partial.
            None => full,
            // Diff source or full-frame hold mode (Diff/Region/Regions) on a FullFrameOnly panel
            // -> expand changed bounds to full frame so hold codes cover unchanged pixels.
            Some(_)
                if partial_requires_full_frame
                    && (self.before.is_some() || has_full_frame_hold_baseline) =>
            {
                full
            }
            // Explicit Region/Regions or sub-rect Diff on a sub-rect-capable panel -> preserve.
            Some(rect) => Some(rect),
        }
    }

    fn applied_rects(
        &self,
        kind: UpdateKind,
        partial_requires_full_frame: bool,
        has_full_frame_hold_baseline: bool,
    ) -> Vec<PartialRect> {
        if kind != UpdateKind::Partial {
            return Vec::new();
        }
        if let Some(rects) = &self.requested_rects {
            return rects.clone();
        }
        self.effective_partial_rect(partial_requires_full_frame, has_full_frame_hold_baseline)
            .into_iter()
            .collect()
    }

    fn pack_for_kind(
        &self,
        kind: UpdateKind,
        baseline: Option<&IndexedFrame>,
        partial_requires_full_frame: bool,
        drive_mode_summary: Option<&crate::coordinator::types::DriveModeSummary>,
    ) -> Result<Vec<u8>, UpdateError> {
        if let Some(mode) = drive_mode_summary {
            validate_frame_scheme_for_mode(&self.after, mode, self.multipass.is_some())?;
        }
        if kind != UpdateKind::Partial {
            if self.before.is_some() {
                return Err(UpdateError::InvalidSource(
                    "Diff can only be used with UpdateKind::Partial".into(),
                ));
            }
            if let Some(mp) = &self.multipass {
                return pack_multipass_full(&self.after, mp);
            }
            return self.after.pack_full();
        }
        let has_full_frame_hold_baseline = drive_mode_summary
            .is_some_and(|m| m.hold_spec().is_some())
            && (self.before.is_some() || baseline.is_some());
        let Some(rect) =
            self.effective_partial_rect(partial_requires_full_frame, has_full_frame_hold_baseline)
        else {
            return if self.is_unchanged {
                Ok(Vec::new())
            } else {
                Err(UpdateError::InvalidRect(
                    "partial update requires non-zero panel dimensions".into(),
                ))
            };
        };
        let base = self
            .before
            .as_ref()
            .or(baseline)
            .ok_or(UpdateError::MissingBaseline)?;
        validate_matching_frame(base, &self.after)?;
        let composite_owned = if let Some(rects) = &self.requested_rects {
            if rects.len() != 1 || rects[0] != rect {
                let mut composite = base.clone();
                for &r in rects {
                    patch_frame_rect(&mut composite, &self.after, r)?;
                }
                Some(composite)
            } else {
                None
            }
        } else {
            None
        };
        let target = composite_owned.as_ref().unwrap_or(&self.after);
        if let Some(mode) = drive_mode_summary {
            let validated = mode
                .validate_partial(target.scheme as u8, target.width, target.height, rect)
                .map_err(map_drive_mode_error)?;
            return pack_configured_drive_partial(base, target, validated);
        }
        pack_two_plane_partial(base, target, rect)
    }
}

struct PendingSubmit {
    request_id: u64,
    kind: UpdateKind,
    source: PreparedSource,
    options: UpdateOptions,
    reply: OneshotSender<Result<SubmitAck, UpdateError>>,
    outcome_tx: Option<OneshotSender<Result<UpdateOutcome, UpdateError>>>,
}

enum DriverCommand {
    Submit(PendingSubmit),
    WaitOutcome {
        job: UpdateJob,
        reply: OneshotSender<Result<UpdateOutcome, UpdateError>>,
    },
}

enum SubmitAck {
    Unchanged(UpdateOutcome),
    Submitted(UpdateJob),
}

#[derive(Default)]
struct CancelMailboxState {
    cancelled_jobs: BTreeSet<JobId>,
    cancelled_requests: BTreeSet<u64>,
    cancel_replies: BTreeMap<JobId, Vec<OneshotSender<Result<(), UpdateError>>>>,
}

struct CancelOnDrop {
    cmd_tx: AsyncQueueSender<DriverCommand>,
    cancel_mailbox: Arc<Mutex<CancelMailboxState>>,
    request_id: Option<u64>,
    job: Option<UpdateJob>,
}

impl CancelOnDrop {
    fn disarm(&mut self) {
        self.request_id = None;
        self.job = None;
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(job) = self.job.take() {
            if let Some(job_id) = job.job_id {
                self.cancel_mailbox
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .cancelled_jobs
                    .insert(job_id);
                let _ = self.cmd_tx.send_signal();
            }
        } else if let Some(request_id) = self.request_id.take() {
            self.cancel_mailbox
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .cancelled_requests
                .insert(request_id);
            let _ = self.cmd_tx.send_signal();
        }
    }
}

/// Cloneable async handle to a display update session driven by [`DisplayDriver`].
#[derive(Clone)]
pub struct Display {
    session_id: u64,
    cmd_tx: AsyncQueueSender<DriverCommand>,
    cancel_mailbox: Arc<Mutex<CancelMailboxState>>,
    events: Arc<Mutex<VecDeque<UpdateEvent>>>,
    next_request_id: Arc<AtomicU64>,
}

impl Display {
    /// Creates a `(Display, DisplayDriver)` pair using the production OS CSPRNG
    /// [`OsRandomEtagSource`].
    ///
    /// Spawn or poll [`DisplayDriver::run`] on your async runtime so [`Display::update`]
    /// and [`Display::cancel`] can make progress concurrently.
    pub fn new<T, C, A, S>(
        device_id: DeviceId,
        caller: CallerId,
        coordinator: Coordinator<S>,
        auth: A,
        transport: T,
        clock: C,
    ) -> (Self, DisplayDriver<T, C, A, S, OsRandomEtagSource>)
    where
        T: AsyncTransport,
        C: AsyncClock,
        A: Authenticator,
        S: Storage,
    {
        Self::new_with_etag_source(
            device_id,
            caller,
            coordinator,
            auth,
            transport,
            clock,
            OsRandomEtagSource,
        )
    }

    /// Creates a `(Display, DisplayDriver)` pair with an explicit [`EtagSource`]
    /// (for deterministic unit/vector tests or custom platform CSPRNGs such as Web Crypto on `wasm32`).
    pub fn new_with_etag_source<T, C, A, S, E>(
        device_id: DeviceId,
        caller: CallerId,
        coordinator: Coordinator<S>,
        auth: A,
        transport: T,
        clock: C,
        etag_source: E,
    ) -> (Self, DisplayDriver<T, C, A, S, E>)
    where
        T: AsyncTransport,
        C: AsyncClock,
        A: Authenticator,
        S: Storage,
        E: EtagSource,
    {
        let session_id = NEXT_DISPLAY_SESSION_ID.fetch_add(1, Ordering::Relaxed);
        let (cmd_tx, cmd_rx) = async_queue(MAX_COMMAND_QUEUE);
        let cancel_mailbox = Arc::new(Mutex::new(CancelMailboxState::default()));
        let events = Arc::new(Mutex::new(VecDeque::with_capacity(MAX_EVENTS)));
        let handle = Self {
            session_id,
            cmd_tx,
            cancel_mailbox: Arc::clone(&cancel_mailbox),
            events: Arc::clone(&events),
            next_request_id: Arc::new(AtomicU64::new(1)),
        };
        let driver = DisplayDriver {
            session_id,
            device_id,
            caller,
            permissions: CallerPermissions::default(),
            coordinator,
            auth,
            transport,
            clock,
            cmd_rx,
            cancel_mailbox,
            events,
            next_run: 1,
            etag_source,
            confirmed_baseline: None,
            pending_submissions: VecDeque::new(),
            cancelled_requests: HashSet::new(),
            request_to_job: HashMap::new(),
            active_runs: BTreeMap::new(),
            waiters: BTreeMap::new(),
            completed: BTreeMap::new(),
            completed_order: VecDeque::new(),
        };
        (handle, driver)
    }

    /// Returns a snapshot of recorded update events.
    pub fn events(&self) -> Vec<UpdateEvent> {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    /// Drains and returns all currently buffered update events in FIFO order.
    ///
    /// Streaming consumers should use this instead of [`Display::events`] so
    /// processed events are discarded immediately and never stall at `MAX_EVENTS`.
    pub fn drain_events(&self) -> Vec<UpdateEvent> {
        let mut guard = self.events.lock().unwrap_or_else(|e| e.into_inner());
        guard.drain(..).collect()
    }

    /// Submits an update with default [`UpdateOptions`] and awaits terminal confirmation.
    ///
    /// Dropping the returned future at any point (even before submission acknowledgement)
    /// sends a cooperative cancel request.
    pub async fn update<Src: UpdateSource>(
        &self,
        kind: UpdateKind,
        source: Src,
    ) -> Result<UpdateOutcome, UpdateError> {
        self.update_with_options(kind, source, UpdateOptions::default())
            .await
    }

    /// Submits an update with explicit [`UpdateOptions`] and awaits terminal confirmation.
    ///
    /// Dropping the returned future at any point (even before submission acknowledgement)
    /// sends a cooperative cancel request.
    pub async fn update_with_options<Src: UpdateSource>(
        &self,
        kind: UpdateKind,
        source: Src,
        options: UpdateOptions,
    ) -> Result<UpdateOutcome, UpdateError> {
        let request_id = self.next_request_id.fetch_add(1, Ordering::Relaxed);
        let mut guard = CancelOnDrop {
            cmd_tx: self.cmd_tx.clone(),
            cancel_mailbox: Arc::clone(&self.cancel_mailbox),
            request_id: Some(request_id),
            job: None,
        };
        let prepared = PreparedSource::from_source(&source);
        let (tx, rx) = oneshot();
        let (outcome_tx, outcome_rx) = oneshot();
        if let Err(err) = self.cmd_tx.send(DriverCommand::Submit(PendingSubmit {
            request_id,
            kind,
            source: prepared,
            options,
            reply: tx,
            outcome_tx: Some(outcome_tx),
        })) {
            guard.disarm();
            return Err(map_send_error(err));
        }
        let job = match rx
            .await
            .ok_or_else(|| UpdateError::Transport("display driver stopped".into()))??
        {
            SubmitAck::Unchanged(outcome) => {
                guard.disarm();
                return Ok(outcome);
            }
            SubmitAck::Submitted(job) => job,
        };
        guard.job = Some(job);
        let outcome = outcome_rx
            .await
            .ok_or_else(|| UpdateError::Transport("display driver stopped".into()))?;
        guard.disarm();
        outcome
    }

    /// Submits one update job onto the driver without waiting for refresh completion.
    pub async fn submit<Src: UpdateSource>(
        &self,
        kind: UpdateKind,
        source: Src,
        options: UpdateOptions,
    ) -> Result<UpdateJob, UpdateError> {
        let request_id = self.next_request_id.fetch_add(1, Ordering::Relaxed);
        let prepared = PreparedSource::from_source(&source);
        let (tx, rx) = oneshot();
        self.cmd_tx
            .send(DriverCommand::Submit(PendingSubmit {
                request_id,
                kind,
                source: prepared,
                options,
                reply: tx,
                outcome_tx: None,
            }))
            .map_err(map_send_error)?;
        match rx
            .await
            .ok_or_else(|| UpdateError::Transport("display driver stopped".into()))??
        {
            SubmitAck::Submitted(job) => Ok(job),
            SubmitAck::Unchanged(outcome) => Ok(UpdateJob {
                run_id: outcome.run_id,
                session_id: self.session_id,
                job_id: None,
                unchanged_outcome: Some(outcome),
            }),
        }
    }

    /// Requests cooperative cancellation of a submitted update job.
    pub async fn cancel(&self, job: UpdateJob) -> Result<(), UpdateError> {
        if job.session_id != self.session_id {
            return Err(UpdateError::InvalidSource(
                "job handle belongs to a different display session".into(),
            ));
        }
        let Some(job_id) = job.job_id else {
            return Ok(());
        };
        let (tx, rx) = oneshot();
        {
            let mut mailbox = self
                .cancel_mailbox
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            mailbox.cancelled_jobs.insert(job_id);
            mailbox.cancel_replies.entry(job_id).or_default().push(tx);
        }
        if let Err(err) = self.cmd_tx.send_signal() {
            let mut mailbox = self
                .cancel_mailbox
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            mailbox.cancelled_jobs.remove(&job_id);
            mailbox.cancel_replies.remove(&job_id);
            return Err(map_send_error(err));
        }
        rx.await
            .ok_or_else(|| UpdateError::Transport("display driver stopped".into()))?
    }

    /// Awaits the terminal outcome of a previously submitted [`UpdateJob`].
    pub async fn wait_outcome(&self, job: UpdateJob) -> Result<UpdateOutcome, UpdateError> {
        if job.session_id != self.session_id {
            return Err(UpdateError::InvalidSource(
                "job handle belongs to a different display session".into(),
            ));
        }
        if let Some(outcome) = job.unchanged_outcome {
            return Ok(outcome);
        }
        let (tx, rx) = oneshot();
        self.cmd_tx
            .send(DriverCommand::WaitOutcome { job, reply: tx })
            .map_err(map_send_error)?;
        rx.await
            .ok_or_else(|| UpdateError::Transport("display driver stopped".into()))?
    }
}

fn map_send_error(err: QueueSendError) -> UpdateError {
    match err {
        QueueSendError::Closed => UpdateError::Transport("display driver stopped".into()),
        QueueSendError::Full => UpdateError::Transport("display command queue full".into()),
    }
}

struct ActiveRunMeta {
    run_id: UpdateRunId,
    fixture_id: Option<String>,
    start_ms: u64,
    sub_id: Option<SubscriptionId>,
    expected_after: IndexedFrame,
    kind: UpdateKind,
    affected_bounds: Option<PartialRect>,
}

/// Owned async event loop driving [`Coordinator`], [`AsyncTransport`], and [`AsyncClock`].
pub struct DisplayDriver<T, C, A, S: Storage, E: EtagSource = OsRandomEtagSource> {
    session_id: u64,
    device_id: DeviceId,
    caller: CallerId,
    permissions: CallerPermissions,
    coordinator: Coordinator<S>,
    auth: A,
    transport: T,
    clock: C,
    cmd_rx: AsyncQueueReceiver<DriverCommand>,
    cancel_mailbox: Arc<Mutex<CancelMailboxState>>,
    events: Arc<Mutex<VecDeque<UpdateEvent>>>,
    next_run: u64,
    etag_source: E,
    confirmed_baseline: Option<ConfirmedBaseline>,
    pending_submissions: VecDeque<PendingSubmit>,
    cancelled_requests: HashSet<u64>,
    request_to_job: HashMap<u64, JobId>,
    active_runs: BTreeMap<JobId, ActiveRunMeta>,
    waiters: BTreeMap<JobId, Vec<OneshotSender<Result<UpdateOutcome, UpdateError>>>>,
    completed: BTreeMap<JobId, Result<UpdateOutcome, UpdateError>>,
    completed_order: VecDeque<JobId>,
}

impl<T, C, A, S: Storage, E: EtagSource> Drop for DisplayDriver<T, C, A, S, E> {
    fn drop(&mut self) {
        let mut mailbox = self
            .cancel_mailbox
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        mailbox.cancelled_jobs.clear();
        mailbox.cancelled_requests.clear();
        mailbox.cancel_replies.clear();
    }
}

impl<T, C, A, S, E> DisplayDriver<T, C, A, S, E>
where
    T: AsyncTransport,
    C: AsyncClock,
    A: Authenticator,
    S: Storage,
    E: EtagSource,
{
    pub fn transport(&self) -> &T {
        &self.transport
    }

    pub fn transport_mut(&mut self) -> &mut T {
        &mut self.transport
    }

    pub fn coordinator_mut(&mut self) -> &mut Coordinator<S> {
        &mut self.coordinator
    }

    /// Returns the single atomic [`ConfirmedBaseline`] currently believed to be
    /// displayed on the panel, if any.
    pub fn confirmed_baseline(&self) -> Option<&ConfirmedBaseline> {
        self.confirmed_baseline.as_ref()
    }

    fn current_baseline_context(&self) -> (DisplayBaselineIdentity, Option<[u8; 32]>) {
        let ctx = self.coordinator.device_baseline_context(self.device_id);
        (
            DisplayBaselineIdentity {
                device_id: self.device_id,
                target: ctx.and_then(|c| c.target),
                panel: ctx.and_then(|c| c.panel),
            },
            ctx.and_then(|c| c.config_hash),
        )
    }

    fn reconcile_confirmed_baseline(&mut self) {
        let Some(base) = self.confirmed_baseline.as_ref() else {
            return;
        };
        let coordinator_etag = self
            .coordinator
            .partial_state(self.device_id)
            .and_then(|ps| ps.displayed_etag());
        let (identity, config_hash) = self.current_baseline_context();
        if !base.matches_context(coordinator_etag, identity, config_hash) {
            self.confirmed_baseline = None;
        }
    }

    fn invalidate_confirmed_baseline(&mut self, reason: InvalidationReason) {
        self.confirmed_baseline = None;
        self.coordinator
            .invalidate_partial_state(self.device_id, reason);
    }

    fn push_event(&self, ev: UpdateEvent) {
        let mut guard = self.events.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= MAX_EVENTS {
            guard.pop_front();
        }
        guard.push_back(ev);
    }

    fn record_completed(&mut self, job_id: JobId, res: Result<UpdateOutcome, UpdateError>) {
        if self.completed.insert(job_id, res).is_none() {
            self.completed_order.push_back(job_id);
        }
        while self.completed_order.len() > MAX_COMPLETED_CACHE {
            if let Some(evict) = self.completed_order.pop_front() {
                self.completed.remove(&evict);
            }
        }
    }

    /// Atomically seeds a previously confirmed `(etag, frame)` baseline into both
    /// the coordinator's `PartialState` and this driver's [`ConfirmedBaseline`] so
    /// `UpdateKind::Partial` can resume across reconnects.
    ///
    /// A zero `etag` invalidates any existing baseline. Never mutates the
    /// [`EtagSource`] or derives future ETags from the restored value (`OD-203` `R01`).
    pub fn seed_verified_baseline(&mut self, etag: u32, frame: IndexedFrame) {
        let Some(nz) = NonZeroU32::new(etag) else {
            self.invalidate_confirmed_baseline(InvalidationReason::StaleEtag);
            return;
        };
        self.coordinator
            .seed_verified_etag(self.device_id, nz.get());
        let (identity, config_hash) = self.current_baseline_context();
        self.confirmed_baseline = Some(ConfirmedBaseline::new(nz, frame, identity, config_hash));
    }

    /// Configures whether jobs submitted by this driver require session
    /// authentication through [`Coordinator`]'s [`Authenticator`] port.
    pub fn set_require_auth(&mut self, require_auth: bool) {
        self.permissions.require_auth = require_auth;
    }

    /// Runs the coordinator/transport/timer loop until all [`Display`] handles are dropped
    /// and in-flight jobs finish, or the transport closes.
    pub async fn run(mut self) {
        let mut pending_event: Option<CoordinatorEvent> = None;
        loop {
            let now_ms = self.clock.now_ms();
            self.pump_pending_submissions(now_ms);
            let turn = self
                .coordinator
                .step_turn(now_ms, pending_event.take(), &mut self.auth);
            self.reconcile_confirmed_baseline();
            let eff = turn.effects.into_vec();
            if !eff.is_empty() {
                self.transport.dispatch(eff, now_ms).await;
            }
            self.drain_progress_and_completions(self.clock.now_ms());
            let mut next_wake = turn.next_wake;
            if self.active_runs.is_empty() && !self.pending_submissions.is_empty() {
                let retry_ms = self.clock.now_ms();
                self.pump_pending_submissions(retry_ms);
                let turn2 = self.coordinator.step_turn(retry_ms, None, &mut self.auth);
                self.reconcile_confirmed_baseline();
                let eff2 = turn2.effects.into_vec();
                if !eff2.is_empty() {
                    self.transport.dispatch(eff2, retry_ms).await;
                }
                self.drain_progress_and_completions(self.clock.now_ms());
                next_wake = turn2.next_wake;
            }
            if self.cmd_rx.take_signal() {
                self.drain_cancel_mailbox(self.clock.now_ms()).await;
                next_wake = self.coordinator.wake_plan(self.clock.now_ms());
            }
            if self.cmd_rx.is_closed()
                && self.active_runs.is_empty()
                && self.pending_submissions.is_empty()
            {
                break;
            }
            let sleep_fut = match next_wake {
                WakePlan::Ready => continue,
                WakePlan::WaitUntil(d) => Some(self.clock.sleep_until(d)),
                WakePlan::Parked => None,
            };
            let cmd_fut = (!self.cmd_rx.is_closed()).then(|| self.cmd_rx.recv_or_signal());
            match select3(self.transport.next_event(), cmd_fut, sleep_fut).await {
                Select3::First(Some(ev)) => {
                    pending_event = Some(ev);
                }
                Select3::First(None) => {
                    self.fail_all_pending("transport closed");
                    break;
                }
                Select3::Second(Some(QueueItem::Signal)) => {
                    self.drain_cancel_mailbox(self.clock.now_ms()).await;
                }
                Select3::Second(Some(QueueItem::Item(cmd))) => self.handle_command(cmd).await,
                Select3::Second(None) => {
                    if self.active_runs.is_empty() && self.pending_submissions.is_empty() {
                        break;
                    }
                }
                Select3::Third(()) => {}
            }
        }
    }

    async fn drain_cancel_mailbox(&mut self, now_ms: u64) {
        let (req_ids, job_ids, mut replies) = {
            let mut mailbox = self
                .cancel_mailbox
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let req_ids: Vec<u64> = mailbox.cancelled_requests.iter().copied().collect();
            mailbox.cancelled_requests.clear();
            let job_ids: Vec<JobId> = mailbox.cancelled_jobs.iter().copied().collect();
            mailbox.cancelled_jobs.clear();
            let replies = core::mem::take(&mut mailbox.cancel_replies);
            (req_ids, job_ids, replies)
        };

        for request_id in req_ids {
            if let Some(pos) = self
                .pending_submissions
                .iter()
                .position(|p| p.request_id == request_id)
            {
                if let Some(removed) = self.pending_submissions.remove(pos) {
                    if !removed.reply.is_closed() {
                        removed.reply.send(Err(UpdateError::Cancelled));
                    }
                }
            } else if let Some(job_id) = self.request_to_job.remove(&request_id) {
                if let Ok(eff) = self.coordinator.cancel_job(now_ms, &self.caller, job_id) {
                    if !eff.is_empty() {
                        self.transport.dispatch(eff, now_ms).await;
                    }
                    self.drain_progress_and_completions(self.clock.now_ms());
                }
            } else {
                if self.cancelled_requests.len() >= MAX_CANCELLED_REQUESTS {
                    self.cancelled_requests.clear();
                }
                self.cancelled_requests.insert(request_id);
            }
        }

        for job_id in job_ids {
            let res = match self.coordinator.cancel_job(now_ms, &self.caller, job_id) {
                Ok(eff) => {
                    if !eff.is_empty() {
                        self.transport.dispatch(eff, now_ms).await;
                    }
                    self.drain_progress_and_completions(self.clock.now_ms());
                    Ok(())
                }
                Err(e) => Err(UpdateError::Transport(format!("cancel failed: {e:?}"))),
            };
            if let Some(txs) = replies.remove(&job_id) {
                for tx in txs {
                    tx.send(res.clone());
                }
            }
        }
    }

    async fn handle_command(&mut self, cmd: DriverCommand) {
        let now_ms = self.clock.now_ms();
        match cmd {
            DriverCommand::Submit(pending) => {
                if pending.reply.is_closed() || self.cancelled_requests.remove(&pending.request_id)
                {
                    if !pending.reply.is_closed() {
                        pending.reply.send(Err(UpdateError::Cancelled));
                    }
                    return;
                }
                if !self.active_runs.is_empty() {
                    if self.pending_submissions.len() >= MAX_PENDING_SUBMISSIONS {
                        pending.reply.send(Err(UpdateError::Transport(
                            "pending update queue full".into(),
                        )));
                    } else {
                        self.pending_submissions.push_back(pending);
                    }
                    return;
                }
                self.execute_pending_submit(now_ms, pending);
            }
            DriverCommand::WaitOutcome { job, reply } => {
                if job.session_id != self.session_id {
                    reply.send(Err(UpdateError::InvalidSource(
                        "job handle belongs to a different display session".into(),
                    )));
                    return;
                }
                if let Some(outcome) = job.unchanged_outcome {
                    reply.send(Ok(outcome));
                    return;
                }
                let Some(job_id) = job.job_id else {
                    reply.send(Err(UpdateError::Transport("unknown or expired job".into())));
                    return;
                };
                if let Some(res) = self.completed.remove(&job_id) {
                    reply.send(res);
                } else if self.active_runs.contains_key(&job_id) {
                    self.waiters.entry(job_id).or_default().push(reply);
                } else {
                    reply.send(Err(UpdateError::Transport("unknown or expired job".into())));
                }
            }
        }
    }

    fn pump_pending_submissions(&mut self, now_ms: u64) {
        while self.active_runs.is_empty() {
            let Some(pending) = self.pending_submissions.pop_front() else {
                break;
            };
            if pending.reply.is_closed() || self.cancelled_requests.remove(&pending.request_id) {
                if !pending.reply.is_closed() {
                    pending.reply.send(Err(UpdateError::Cancelled));
                }
                continue;
            }
            self.execute_pending_submit(now_ms, pending);
        }
    }

    fn execute_pending_submit(&mut self, now_ms: u64, pending: PendingSubmit) {
        let request_id = pending.request_id;
        let mut outcome_tx = pending.outcome_tx;
        let res = self.submit_prepared(now_ms, pending.kind, pending.source, pending.options);
        if let Ok(SubmitAck::Submitted(job)) = &res {
            if let Some(job_id) = job.job_id {
                self.request_to_job.insert(request_id, job_id);
                if let Some(tx) = outcome_tx.take() {
                    self.waiters.entry(job_id).or_default().push(tx);
                }
            }
        }
        pending.reply.send(res);
    }

    fn validate_diff_prior(&self, before: &IndexedFrame) -> Result<(), UpdateError> {
        let Some(base) = self.confirmed_baseline.as_ref() else {
            return Err(UpdateError::MissingBaseline);
        };
        let frame = base.frame();
        if frame.width != before.width
            || frame.height != before.height
            || frame.scheme != before.scheme
            || frame.layout != before.layout
            || frame.pixels != before.pixels
        {
            return Err(UpdateError::StaleBaseline);
        }
        Ok(())
    }

    fn submit_prepared(
        &mut self,
        now_ms: u64,
        kind: UpdateKind,
        source: PreparedSource,
        options: UpdateOptions,
    ) -> Result<SubmitAck, UpdateError> {
        self.reconcile_confirmed_baseline();
        let effective_caps = self
            .coordinator
            .effective_upload_capabilities(self.device_id, options.drive_mode)
            .ok_or_else(|| UpdateError::Unsupported("unknown device".into()))?;
        let caps = effective_caps.transfer_caps;
        let partial_requires_full_frame = effective_caps.partial_requires_full_frame;
        let drive_mode_summary = options
            .drive_mode
            .and_then(|mode_idx| {
                self.coordinator
                    .drive_mode_summary(self.device_id, mode_idx)
            })
            .cloned();
        let supports_fast_refresh = self.coordinator.supports_fast_refresh(self.device_id);
        let max_payload = self
            .coordinator
            .selected_route_payload(self.device_id)
            .unwrap_or(244);

        if let Some(mode) = drive_mode_summary.as_ref() {
            validate_frame_scheme_for_mode(&source.after, mode, source.multipass.is_some())?;
        }

        if kind == UpdateKind::Partial {
            if let Some(before) = source.before.as_ref() {
                self.validate_diff_prior(before)?;
            }
        }

        let baseline = self
            .confirmed_baseline
            .as_ref()
            .map_or(UploadBaseline::None, |b| UploadBaseline::Verified {
                etag: b.etag().get(),
            });

        if source.is_unchanged && kind == UpdateKind::Partial {
            let probe_rect = if partial_requires_full_frame {
                (source.width >= 8 && source.height >= 1).then_some(PartialRect {
                    x: 0,
                    y: 0,
                    w: source.width,
                    h: source.height,
                })
            } else {
                source.partial_rect.or_else(|| {
                    let align = effective_caps.partial_rect_alignment.max(8);
                    (source.width >= align && source.height >= 1).then_some(PartialRect {
                        x: 0,
                        y: 0,
                        w: align,
                        h: 1,
                    })
                })
            };
            if let (Some(mode), Some(rect)) = (drive_mode_summary.as_ref(), source.partial_rect) {
                let _ = mode
                    .validate_partial(source.after.scheme as u8, source.width, source.height, rect)
                    .map_err(map_drive_mode_error)?;
            }
            let policy_req = UploadPolicyRequest {
                kind,
                width: source.width,
                height: source.height,
                partial_rect: probe_rect,
                baseline,
                need_committed_etag: true,
                supports_fast_refresh,
                partial_requires_full_frame,
                compression: options.compression,
                max_payload,
                security: options.security,
                require_auth: options.require_auth,
            };
            let _ = plan_upload(&caps, &policy_req).map_err(map_policy_error)?;

            let run_id = UpdateRunId(self.next_run);
            self.next_run += 1;
            let outcome = UpdateOutcome {
                run_id,
                confirmed_kind: UpdateKind::Partial,
                affected_bounds: None,
                committed_etag: None,
                unchanged: true,
                retransmissions: 0,
            };
            self.push_event(UpdateEvent {
                run_id,
                offset_us: 0,
                fixture_id: options.fixture_id,
                kind: UpdateEventKind::Completed(outcome),
            });
            return Ok(SubmitAck::Unchanged(outcome));
        }

        let run_id = UpdateRunId(self.next_run);
        self.next_run += 1;

        let has_full_frame_hold_baseline = drive_mode_summary
            .as_ref()
            .is_some_and(|m| m.hold_spec().is_some())
            && (source.before.is_some() || self.confirmed_baseline.is_some());
        let effective_partial_rect = if kind == UpdateKind::Partial {
            source.effective_partial_rect(partial_requires_full_frame, has_full_frame_hold_baseline)
        } else {
            source.partial_rect
        };
        let policy_req = UploadPolicyRequest {
            kind,
            width: source.width,
            height: source.height,
            partial_rect: effective_partial_rect,
            baseline,
            need_committed_etag: options.establish_baseline || kind == UpdateKind::Partial,
            supports_fast_refresh,
            partial_requires_full_frame,
            compression: options.compression,
            max_payload,
            security: options.security,
            require_auth: options.require_auth,
        };
        let plan = plan_upload(&caps, &policy_req).map_err(map_policy_error)?;
        let baseline_frame_ref = self
            .confirmed_baseline
            .as_ref()
            .map(ConfirmedBaseline::frame);
        let frame_bytes = source.pack_for_kind(
            kind,
            baseline_frame_ref,
            partial_requires_full_frame,
            drive_mode_summary.as_ref(),
        )?;
        let applied_rects = source.applied_rects(
            kind,
            partial_requires_full_frame,
            has_full_frame_hold_baseline,
        );
        let expected_after = if kind == UpdateKind::Partial {
            let mut composite = self
                .confirmed_baseline
                .as_ref()
                .ok_or(UpdateError::MissingBaseline)?
                .frame()
                .clone();
            for &r in &applied_rects {
                let _ = patch_frame_rect(&mut composite, &source.after, r);
            }
            composite
        } else {
            source.after
        };

        let new_etag = if plan.can_commit_etag
            && (kind == UpdateKind::Partial || options.establish_baseline)
        {
            Some(self.etag_source.next_etag().get())
        } else {
            None
        };

        let spec = UploadImageSpec {
            frame_bytes,
            width: source.width,
            height: source.height,
            want_partial: kind == UpdateKind::Partial,
            partial_rect: plan.partial_rect,
            new_etag,
            refresh_mode: match kind {
                UpdateKind::Full => UploadRefreshMode::Full,
                UpdateKind::Fast => UploadRefreshMode::Fast,
                UpdateKind::Partial => UploadRefreshMode::Partial,
            },
            prefer_compression: plan.encoding == UploadEncoding::Compressed,
            require_auth: options.require_auth,
            security: options.security,
            drive_mode: options.drive_mode,
        };

        let job_id = self
            .coordinator
            .submit_job(
                now_ms,
                self.caller.clone(),
                self.permissions,
                self.device_id,
                RouteSelection::Automatic,
                JobSpec::UploadImage(spec),
            )
            .map_err(map_reject_reason)?;
        let sub_id = self
            .coordinator
            .subscribe_progress(&self.caller, job_id)
            .ok();

        self.push_event(UpdateEvent {
            run_id,
            offset_us: 0,
            fixture_id: options.fixture_id.clone(),
            kind: UpdateEventKind::Submitted,
        });
        self.active_runs.insert(
            job_id,
            ActiveRunMeta {
                run_id,
                fixture_id: options.fixture_id,
                start_ms: now_ms,
                sub_id,
                expected_after,
                kind,
                affected_bounds: plan.partial_rect,
            },
        );
        Ok(SubmitAck::Submitted(UpdateJob {
            run_id,
            session_id: self.session_id,
            job_id: Some(job_id),
            unchanged_outcome: None,
        }))
    }

    fn drain_progress_and_completions(&mut self, now_ms: u64) {
        let jobs: Vec<JobId> = self.active_runs.keys().copied().collect();
        for job_id in jobs {
            if let Some(meta) = self.active_runs.get(&job_id) {
                if let Some(sub_id) = meta.sub_id {
                    let drained = self.coordinator.drain_progress(sub_id);
                    let run_id = meta.run_id;
                    let fixture_id = meta.fixture_id.clone();
                    let start_ms = meta.start_ms;
                    if let Some(JobProgress {
                        units,
                        sent,
                        acknowledged,
                        total,
                        ..
                    }) = drained
                    {
                        self.push_event(UpdateEvent {
                            run_id,
                            offset_us: now_ms.saturating_sub(start_ms) * 1_000,
                            fixture_id,
                            kind: UpdateEventKind::Progress {
                                units: units.into(),
                                sent,
                                completed: acknowledged,
                                total,
                            },
                        });
                    }
                }
            }

            let lookup = self.coordinator.lookup_result(now_ms, &self.caller, job_id);
            if matches!(lookup, ResultLookup::Pending) {
                continue;
            }
            let Some(meta) = self.active_runs.remove(&job_id) else {
                continue;
            };
            self.request_to_job.retain(|_, &mut jid| jid != job_id);
            let res = self.resolve_lookup(now_ms, meta, lookup);
            let mut delivered_live_waiter = false;
            if let Some(waiters) = self.waiters.remove(&job_id) {
                for tx in waiters {
                    if !tx.is_closed() {
                        delivered_live_waiter = true;
                        tx.send(res.clone());
                    }
                }
            }
            if !delivered_live_waiter {
                self.record_completed(job_id, res);
            }
        }
    }

    fn resolve_lookup(
        &mut self,
        now_ms: u64,
        meta: ActiveRunMeta,
        lookup: ResultLookup,
    ) -> Result<UpdateOutcome, UpdateError> {
        let offset_us = now_ms.saturating_sub(meta.start_ms) * 1_000;
        let run_id = meta.run_id;
        let fixture_id = meta.fixture_id;
        match lookup {
            ResultLookup::Pending => unreachable!(),
            ResultLookup::Unknown | ResultLookup::Expired => {
                Err(UpdateError::Transport("unknown or expired job".into()))
            }
            ResultLookup::Unauthorized => {
                Err(UpdateError::AuthRequired("unauthorized job lookup".into()))
            }
            ResultLookup::Completed(term) => match term {
                TerminalOutcome::Completed(job_res) => {
                    let (committed_etag, retransmissions) = job_res
                        .steps
                        .iter()
                        .rev()
                        .find_map(|step| match step {
                            StepResult::ImageUploaded { etag, retries, .. } => {
                                Some((*etag, *retries))
                            }
                            _ => None,
                        })
                        .unwrap_or((None, 0));
                    let outcome = UpdateOutcome {
                        run_id,
                        confirmed_kind: meta.kind,
                        affected_bounds: meta.affected_bounds,
                        committed_etag,
                        unchanged: false,
                        retransmissions,
                    };
                    if let Some(nz_etag) = outcome.committed_etag.and_then(NonZeroU32::new) {
                        let (identity, config_hash) = self.current_baseline_context();
                        self.confirmed_baseline = Some(ConfirmedBaseline::new(
                            nz_etag,
                            meta.expected_after,
                            identity,
                            config_hash,
                        ));
                    } else {
                        self.confirmed_baseline = None;
                    }
                    self.push_event(UpdateEvent {
                        run_id,
                        offset_us,
                        fixture_id,
                        kind: UpdateEventKind::Completed(outcome),
                    });
                    Ok(outcome)
                }
                TerminalOutcome::CancelledBeforeSubmission => {
                    self.push_event(UpdateEvent {
                        run_id,
                        offset_us,
                        fixture_id,
                        kind: UpdateEventKind::Cancelled,
                    });
                    Err(UpdateError::Cancelled)
                }
                TerminalOutcome::Cancelled {
                    outcome_uncertain, ..
                } => {
                    if outcome_uncertain {
                        let err = UpdateError::UncertainOutcome(
                            "cancelled after commit may have started".into(),
                        );
                        self.invalidate_confirmed_baseline(InvalidationReason::DeviceChanged);
                        self.push_event(UpdateEvent {
                            run_id,
                            offset_us,
                            fixture_id,
                            kind: UpdateEventKind::Failed(err.clone()),
                        });
                        Err(err)
                    } else {
                        self.reconcile_confirmed_baseline();
                        self.push_event(UpdateEvent {
                            run_id,
                            offset_us,
                            fixture_id,
                            kind: UpdateEventKind::Cancelled,
                        });
                        Err(UpdateError::Cancelled)
                    }
                }
                TerminalOutcome::Rejected(reason) => {
                    self.reconcile_confirmed_baseline();
                    let err = map_reject_reason(reason);
                    self.push_event(UpdateEvent {
                        run_id,
                        offset_us,
                        fixture_id,
                        kind: UpdateEventKind::Failed(err.clone()),
                    });
                    Err(err)
                }
                TerminalOutcome::TimedOut {
                    outcome_uncertain, ..
                } => {
                    let err = if outcome_uncertain {
                        self.invalidate_confirmed_baseline(InvalidationReason::DeviceChanged);
                        UpdateError::UncertainOutcome("refresh or transfer timed out".into())
                    } else {
                        self.reconcile_confirmed_baseline();
                        UpdateError::Timeout
                    };
                    self.push_event(UpdateEvent {
                        run_id,
                        offset_us,
                        fixture_id,
                        kind: UpdateEventKind::Failed(err.clone()),
                    });
                    Err(err)
                }
                TerminalOutcome::Disconnected {
                    outcome_uncertain, ..
                } => {
                    let err = if outcome_uncertain {
                        self.invalidate_confirmed_baseline(InvalidationReason::Reconnect);
                        UpdateError::UncertainOutcome("disconnected during commit".into())
                    } else {
                        self.reconcile_confirmed_baseline();
                        UpdateError::Transport("disconnected".into())
                    };
                    self.push_event(UpdateEvent {
                        run_id,
                        offset_us,
                        fixture_id,
                        kind: UpdateEventKind::Failed(err.clone()),
                    });
                    Err(err)
                }
                TerminalOutcome::Failed {
                    reason,
                    outcome_uncertain,
                    ..
                } => {
                    let err = if outcome_uncertain {
                        self.invalidate_confirmed_baseline(InvalidationReason::DeviceChanged);
                        UpdateError::UncertainOutcome(format!("{reason:?}"))
                    } else {
                        map_failure_reason(reason)
                    };
                    if matches!(err, UpdateError::StaleBaseline) {
                        self.invalidate_confirmed_baseline(InvalidationReason::StaleEtag);
                    } else {
                        self.reconcile_confirmed_baseline();
                    }
                    self.push_event(UpdateEvent {
                        run_id,
                        offset_us,
                        fixture_id,
                        kind: UpdateEventKind::Failed(err.clone()),
                    });
                    Err(err)
                }
                TerminalOutcome::UnknownDeviceOutcome { reason, .. } => {
                    self.invalidate_confirmed_baseline(InvalidationReason::DeviceChanged);
                    let err = UpdateError::UncertainOutcome(reason);
                    self.push_event(UpdateEvent {
                        run_id,
                        offset_us,
                        fixture_id,
                        kind: UpdateEventKind::Failed(err.clone()),
                    });
                    Err(err)
                }
            },
        }
    }

    fn fail_all_pending(&mut self, msg: &str) {
        while let Some(pending) = self.pending_submissions.pop_front() {
            pending.reply.send(Err(UpdateError::Transport(msg.into())));
        }
        let jobs: Vec<JobId> = self.active_runs.keys().copied().collect();
        for job_id in jobs {
            if let Some(meta) = self.active_runs.remove(&job_id) {
                let err = UpdateError::Transport(msg.into());
                self.push_event(UpdateEvent {
                    run_id: meta.run_id,
                    offset_us: 0,
                    fixture_id: meta.fixture_id,
                    kind: UpdateEventKind::Failed(err.clone()),
                });
                if let Some(waiters) = self.waiters.remove(&job_id) {
                    for tx in waiters {
                        tx.send(Err(err.clone()));
                    }
                } else {
                    self.record_completed(job_id, Err(err));
                }
            }
        }
    }
}

fn map_policy_error(err: UploadPolicyError) -> UpdateError {
    match err {
        UploadPolicyError::MissingBaseline => UpdateError::MissingBaseline,
        UploadPolicyError::UnsupportedRefreshMode => {
            UpdateError::Unsupported("requested refresh mode not supported by device".into())
        }
        UploadPolicyError::InvalidPartialRect | UploadPolicyError::PartialRectForFullUpdate => {
            UpdateError::InvalidRect(format!("{err:?}"))
        }
        UploadPolicyError::InvalidDimensions => {
            UpdateError::InvalidSource("invalid zero dimensions".into())
        }
        UploadPolicyError::MtuTooSmall => {
            UpdateError::Unsupported("transport MTU too small for update".into())
        }
    }
}

fn map_reject_reason(reason: RejectReason) -> UpdateError {
    match reason {
        RejectReason::InvalidSpec => UpdateError::InvalidSource("invalid upload spec".into()),
        RejectReason::RouteUnavailable => UpdateError::Unsupported("route unavailable".into()),
        RejectReason::PermissionDenied => UpdateError::AuthRequired("permission denied".into()),
        other => UpdateError::Transport(format!("admission rejected: {other:?}")),
    }
}

fn map_failure_reason(reason: FailureReason) -> UpdateError {
    match reason {
        FailureReason::StaleEtag => UpdateError::StaleBaseline,
        FailureReason::AuthFailed(msg) | FailureReason::PermissionDenied(msg) => {
            UpdateError::AuthRequired(msg)
        }
        other => UpdateError::Transport(format!("{other:?}")),
    }
}
