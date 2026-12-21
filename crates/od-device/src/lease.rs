//! Lightweight, zero-allocation RAII ownership leases for resources shared
//! across concurrent transports (e.g., BLE + Thread sharing one physical
//! display sink or scratch buffer).

#[cfg(target_has_atomic = "8")]
use core::sync::atomic::{AtomicU8, Ordering};

/// Single-owner atomic reservation guard for a shared hardware or RAM resource.
///
/// Transport tags are `1..=255` (`0` means unowned). Ownership is only handed
/// out as an [`OwnerLease`], whose [`Drop`] releases the reservation
/// automatically on early returns, `?`, or cancelled `select!` futures.
#[cfg(target_has_atomic = "8")]
pub struct ExclusiveOwner {
    owner: AtomicU8,
}

#[cfg(target_has_atomic = "8")]
impl ExclusiveOwner {
    pub const fn new() -> Self {
        Self {
            owner: AtomicU8::new(0),
        }
    }

    /// Try to acquire exclusive ownership for `tag` (`1..=255`).
    ///
    /// Returns `None` if `tag == 0` or another lease is currently active.
    pub fn try_acquire(&self, tag: u8) -> Option<OwnerLease<'_>> {
        if tag == 0 {
            return None;
        }
        self.owner
            .compare_exchange(0, tag, Ordering::AcqRel, Ordering::Acquire)
            .ok()?;
        Some(OwnerLease { guard: self, tag })
    }

    /// Returns `true` when the resource is unowned or currently owned by `tag`.
    pub fn is_available_for(&self, tag: u8) -> bool {
        if tag == 0 {
            return false;
        }
        let cur = self.owner.load(Ordering::Acquire);
        cur == 0 || cur == tag
    }

    /// Returns the active owner tag, or `0` if unowned.
    pub fn current_owner(&self) -> u8 {
        self.owner.load(Ordering::Acquire)
    }
}

#[cfg(target_has_atomic = "8")]
impl Default for ExclusiveOwner {
    fn default() -> Self {
        Self::new()
    }
}

/// RAII proof of exclusive ownership over an [`ExclusiveOwner`].
///
/// Dropping the lease releases ownership automatically via compare-exchange,
/// preventing leaked reservations on error returns or future cancellation.
#[cfg(target_has_atomic = "8")]
#[must_use = "dropping an OwnerLease immediately releases exclusive ownership"]
pub struct OwnerLease<'a> {
    guard: &'a ExclusiveOwner,
    tag: u8,
}

#[cfg(target_has_atomic = "8")]
impl OwnerLease<'_> {
    /// Transport tag that holds this lease.
    pub const fn tag(&self) -> u8 {
        self.tag
    }

    /// Explicitly release ownership (equivalent to `drop(self)`).
    pub fn release(self) {}
}

#[cfg(target_has_atomic = "8")]
impl Drop for OwnerLease<'_> {
    fn drop(&mut self) {
        let _ = self
            .guard
            .owner
            .compare_exchange(self.tag, 0, Ordering::AcqRel, Ordering::Acquire);
    }
}

/// Single-core cooperative RAII reservation guard backed by [`core::cell::Cell`].
///
/// Works on targets without hardware atomics (such as `riscv32imc` / ESP32-C3)
/// when all concurrent tasks run on one cooperative executor.
pub struct LocalExclusiveOwner {
    owner: core::cell::Cell<u8>,
}

impl LocalExclusiveOwner {
    pub const fn new() -> Self {
        Self {
            owner: core::cell::Cell::new(0),
        }
    }

    pub fn try_acquire(&self, tag: u8) -> Option<LocalOwnerLease<'_>> {
        if tag == 0 || self.owner.get() != 0 {
            return None;
        }
        self.owner.set(tag);
        Some(LocalOwnerLease { guard: self, tag })
    }

    pub fn is_available_for(&self, tag: u8) -> bool {
        if tag == 0 {
            return false;
        }
        let cur = self.owner.get();
        cur == 0 || cur == tag
    }

    pub fn current_owner(&self) -> u8 {
        self.owner.get()
    }
}

impl Default for LocalExclusiveOwner {
    fn default() -> Self {
        Self::new()
    }
}

/// RAII proof of exclusive ownership over a [`LocalExclusiveOwner`].
#[must_use = "dropping a LocalOwnerLease immediately releases exclusive ownership"]
pub struct LocalOwnerLease<'a> {
    guard: &'a LocalExclusiveOwner,
    tag: u8,
}

impl LocalOwnerLease<'_> {
    pub const fn tag(&self) -> u8 {
        self.tag
    }

    pub fn release(self) {}
}

impl Drop for LocalOwnerLease<'_> {
    fn drop(&mut self) {
        if self.guard.owner.get() == self.tag {
            self.guard.owner.set(0);
        }
    }
}

/// Target-portable RAII exclusive owner: backed by [`ExclusiveOwner`] (`AtomicU8` CAS)
/// on targets with 8-bit atomics, and [`LocalExclusiveOwner`] (`Cell<u8>`) on
/// single-core cooperative targets such as `riscv32imc` (ESP32-C3).
pub struct PortableExclusiveOwner {
    #[cfg(target_has_atomic = "8")]
    inner: ExclusiveOwner,
    #[cfg(not(target_has_atomic = "8"))]
    inner: LocalExclusiveOwner,
}

impl PortableExclusiveOwner {
    pub const fn new() -> Self {
        Self {
            #[cfg(target_has_atomic = "8")]
            inner: ExclusiveOwner::new(),
            #[cfg(not(target_has_atomic = "8"))]
            inner: LocalExclusiveOwner::new(),
        }
    }

    pub fn try_acquire(&self, tag: u8) -> Option<PortableOwnerLease<'_>> {
        self.inner
            .try_acquire(tag)
            .map(|lease| PortableOwnerLease { inner: lease })
    }

    pub fn is_available_for(&self, tag: u8) -> bool {
        self.inner.is_available_for(tag)
    }

    pub fn current_owner(&self) -> u8 {
        self.inner.current_owner()
    }
}

impl Default for PortableExclusiveOwner {
    fn default() -> Self {
        Self::new()
    }
}

/// RAII proof of exclusive ownership over a [`PortableExclusiveOwner`].
#[must_use = "dropping a PortableOwnerLease immediately releases exclusive ownership"]
pub struct PortableOwnerLease<'a> {
    #[cfg(target_has_atomic = "8")]
    inner: OwnerLease<'a>,
    #[cfg(not(target_has_atomic = "8"))]
    inner: LocalOwnerLease<'a>,
}

impl PortableOwnerLease<'_> {
    pub const fn tag(&self) -> u8 {
        self.inner.tag()
    }

    pub fn release(self) {}
}

/// Single-owner shared display sink pool (`OD-137` / `OD-156` / `OD-158`) that
/// arbitrates one physical [`crate::DisplaySink`] across concurrent cooperative
/// transports (e.g. BLE + Thread or BLE + Wi-Fi) without duplicating wrapper
/// boilerplate in board crates.
///
/// Intentionally `!Sync` (`UnsafeCell`): designed for concurrent tasks running
/// on one cooperative Embassy executor.
pub struct SharedDisplayPool<S> {
    owner: PortableExclusiveOwner,
    split_guard: PortableExclusiveOwner,
    sink: core::cell::UnsafeCell<S>,
}

impl<S> SharedDisplayPool<S> {
    pub const fn new(sink: S) -> Self {
        Self {
            owner: PortableExclusiveOwner::new(),
            split_guard: PortableExclusiveOwner::new(),
            sink: core::cell::UnsafeCell::new(sink),
        }
    }

    /// Splits the pool into two distinct transport handles (tags `1` and `2`),
    /// returning `None` if this pool was already split.
    pub fn try_split(&self) -> Option<(LeasedDisplaySink<'_, S>, LeasedDisplaySink<'_, S>)> {
        // Hold `split_guard` permanently (`core::mem::forget`) so `try_split`
        // can succeed at most once per pool, guaranteeing no two live handles
        // ever share a `tag`.
        let guard_lease = self.split_guard.try_acquire(1)?;
        core::mem::forget(guard_lease);
        Some((
            LeasedDisplaySink {
                pool: self,
                tag: 1,
                lease: None,
            },
            LeasedDisplaySink {
                pool: self,
                tag: 2,
                lease: None,
            },
        ))
    }
}

/// Per-transport [`crate::DisplaySink`] handle backed by [`SharedDisplayPool`].
///
/// Enforces RAII lease ownership across multi-await frame transfers (`preheat` ->
/// `begin_frame` -> `write_chunk` -> `refresh` / `abort`) and prevents unowned
/// transports from mutating active drive mode, temperature, or keep-awake state (`C4`).
pub struct LeasedDisplaySink<'a, S> {
    pool: &'a SharedDisplayPool<S>,
    tag: u8,
    lease: Option<PortableOwnerLease<'a>>,
}

impl<'a, S> LeasedDisplaySink<'a, S> {
    fn ensure_lease(&mut self) -> bool {
        if self.lease.is_none() {
            self.lease = self.pool.owner.try_acquire(self.tag);
        }
        self.lease.is_some()
    }

    /// Runs a synchronous closure with `&mut S` only when `self` already holds
    /// the active lease or can temporarily acquire an uncontested lease (`C4`).
    fn with_owned_sync<R>(&mut self, f: impl FnOnce(&mut S) -> R) -> Option<R> {
        if self.lease.is_some() {
            // SAFETY: `self.lease` proves exclusive ownership in `self.pool.owner`
            // for `self.tag`; `try_split` guarantees no other handle shares `self.tag`,
            // and `&mut self` prevents re-entrant borrows on this handle.
            let sink = unsafe { &mut *self.pool.sink.get() };
            Some(f(sink))
        } else {
            let _temp_lease = self.pool.owner.try_acquire(self.tag)?;
            // SAFETY: `_temp_lease` holds exclusive ownership in `self.pool.owner`
            // for the duration of this synchronous call and `&mut S` does not escape.
            let sink = unsafe { &mut *self.pool.sink.get() };
            Some(f(sink))
        }
    }
}

impl<S: crate::DisplaySink> crate::DisplaySink for LeasedDisplaySink<'_, S> {
    type Error = ();

    fn validate_begin_frame(
        &mut self,
        display: crate::DisplayConfiguration,
        partial_rect: Option<crate::PartialRect>,
    ) -> Result<(), ()> {
        self.with_owned_sync(|s| {
            s.validate_begin_frame(display, partial_rect)
                .map_err(|_| ())
        })
        .ok_or(())?
    }

    async fn preheat(&mut self) {
        // Reserve ownership BEFORE powering the rail/HFCLK (`T13`) so a failed
        // start ACK or disconnect before deferred `begin_frame` runs `abort()`.
        if self.ensure_lease() {
            // SAFETY: `self.lease` is `Some`, guaranteeing exclusive access to `S`
            // across this await (no rival handle can acquire `self.pool.owner`).
            let sink = unsafe { &mut *self.pool.sink.get() };
            sink.preheat().await;
        }
    }

    async fn begin_frame(
        &mut self,
        display: crate::DisplayConfiguration,
        partial_rect: Option<crate::PartialRect>,
    ) -> Result<(), ()> {
        if !self.ensure_lease() {
            return Err(());
        }
        // SAFETY: `self.lease` is `Some`, guaranteeing exclusive access to `S`.
        let sink = unsafe { &mut *self.pool.sink.get() };
        let res = sink
            .begin_frame(display, partial_rect)
            .await
            .map_err(|_| ());
        if res.is_err() {
            // Unwind panel power + HFCLK under ownership before releasing (`T13`).
            sink.abort().await;
            self.lease = None;
        }
        res
    }

    async fn write_chunk(&mut self, offset: usize, packed: &[u8]) -> Result<(), ()> {
        if self.lease.is_none() {
            return Err(());
        }
        // SAFETY: `self.lease` is `Some`, guaranteeing exclusive access to `S`.
        let sink = unsafe { &mut *self.pool.sink.get() };
        sink.write_chunk(offset, packed).await.map_err(|_| ())
    }

    async fn refresh(&mut self, mode: crate::RefreshMode) -> Result<(), ()> {
        if self.lease.is_none() {
            return Err(());
        }
        // Keep `self.lease` in `self` across `.await` so if `refresh` is cancelled
        // mid-await, ownership remains held until caller teardown invokes `abort()`
        // to power down the panel rail (`T13`), rather than releasing prematurely.
        // SAFETY: `self.lease` is `Some`, guaranteeing exclusive access to `S`.
        let sink = unsafe { &mut *self.pool.sink.get() };
        let res = sink.refresh(mode).await.map_err(|_| ());
        if res.is_err() {
            sink.abort().await;
        }
        self.lease = None;
        res
    }

    async fn abort(&mut self) {
        if self.lease.is_some() {
            // Keep `self.lease` in `self` until `sink.abort().await` finishes so
            // ownership cannot release before hardware teardown completes.
            // SAFETY: `self.lease` is `Some`, guaranteeing exclusive access to `S`.
            let sink = unsafe { &mut *self.pool.sink.get() };
            sink.abort().await;
            self.lease = None;
        }
    }

    fn select_drive_mode(&mut self, mode: Option<u8>) {
        let _ = self.with_owned_sync(|s| s.select_drive_mode(mode));
    }

    fn set_skip_old_plane(&mut self, skip: bool) {
        let _ = self.with_owned_sync(|s| s.set_skip_old_plane(skip));
    }

    fn set_keep_awake(&mut self, keep_awake: bool) {
        let _ = self.with_owned_sync(|s| s.set_keep_awake(keep_awake));
    }

    fn set_temperature_c(&mut self, temp_c: i8) {
        let _ = self.with_owned_sync(|s| s.set_temperature_c(temp_c));
    }

    fn validate_config_commit(&mut self, blob: &[u8]) -> bool {
        // Require completely idle panel ownership (`current_owner() == 0`) across
        // all transports (`T6` / `OD-97`) before validating a config commit.
        if self.pool.owner.current_owner() != 0 {
            return false;
        }
        self.with_owned_sync(|s| s.validate_config_commit(blob))
            .unwrap_or(false)
    }
}

#[cfg(all(test, target_has_atomic = "8"))]
mod tests {
    use super::*;

    #[test]
    fn lease_enforces_mutual_exclusion_and_auto_releases_on_drop() {
        let owner = ExclusiveOwner::new();
        assert_eq!(owner.current_owner(), 0);
        assert!(owner.try_acquire(0).is_none());
        assert!(!owner.is_available_for(0));

        {
            let lease = owner.try_acquire(1).expect("first acquire succeeds");
            assert_eq!(lease.tag(), 1);
            assert_eq!(owner.current_owner(), 1);
            assert!(owner.is_available_for(1));
            assert!(!owner.is_available_for(2));
            assert!(owner.try_acquire(1).is_none());
            assert!(owner.try_acquire(2).is_none());
            // `lease` drops here without calling `.release()`
        }

        assert_eq!(owner.current_owner(), 0);
        let lease2 = owner
            .try_acquire(2)
            .expect("second transport acquires after drop");
        assert_eq!(lease2.tag(), 2);
        lease2.release();
        assert_eq!(owner.current_owner(), 0);
    }

    #[test]
    fn leased_display_sink_blocks_unowned_setters_and_preserves_lease_across_cancelled_refresh() {
        use crate::{DisplayConfiguration, DisplaySink, PartialRect, RefreshMode};
        use core::future::Future;
        use core::pin::pin;
        use core::task::{Context, Poll, Waker};

        struct FakeSink {
            drive_mode: Option<u8>,
            temp_c: i8,
            keep_awake: bool,
            rail_on: bool,
            block_refresh_once: bool,
            aborts: usize,
        }

        impl DisplaySink for FakeSink {
            type Error = ();
            async fn preheat(&mut self) {
                self.rail_on = true;
            }
            async fn begin_frame(
                &mut self,
                _display: DisplayConfiguration,
                _partial_rect: Option<PartialRect>,
            ) -> Result<(), ()> {
                self.rail_on = true;
                Ok(())
            }
            async fn write_chunk(&mut self, _offset: usize, _packed: &[u8]) -> Result<(), ()> {
                Ok(())
            }
            async fn refresh(&mut self, _mode: RefreshMode) -> Result<(), ()> {
                if self.block_refresh_once {
                    self.block_refresh_once = false;
                    core::future::pending::<()>().await;
                }
                self.rail_on = false;
                Ok(())
            }
            async fn abort(&mut self) {
                self.rail_on = false;
                self.aborts += 1;
            }
            fn select_drive_mode(&mut self, mode: Option<u8>) {
                self.drive_mode = mode;
            }
            fn set_keep_awake(&mut self, keep_awake: bool) {
                self.keep_awake = keep_awake;
            }
            fn set_temperature_c(&mut self, temp_c: i8) {
                self.temp_c = temp_c;
            }
            fn validate_config_commit(&mut self, _blob: &[u8]) -> bool {
                true
            }
        }

        fn poll_once<F: Future>(fut: F) -> Option<F::Output> {
            let mut fut = pin!(fut);
            let waker = Waker::noop();
            let mut cx = Context::from_waker(waker);
            match fut.as_mut().poll(&mut cx) {
                Poll::Ready(v) => Some(v),
                Poll::Pending => None,
            }
        }

        let disp = DisplayConfiguration {
            width: 800,
            height: 480,
            color_scheme: 0,
            supports_partial: true,
        };
        let pool = SharedDisplayPool::new(FakeSink {
            drive_mode: None,
            temp_c: 25,
            keep_awake: false,
            rail_on: false,
            block_refresh_once: true,
            aborts: 0,
        });
        let (mut ble, mut net) = pool.try_split().expect("first split succeeds");
        assert!(pool.try_split().is_none(), "second split must fail");

        // BLE starts a frame and sets its drive mode + temperature.
        ble.select_drive_mode(Some(3));
        ble.set_temperature_c(21);
        assert_eq!(poll_once(ble.begin_frame(disp, None)), Some(Ok(())));

        // Competing IP transport MUST NOT overwrite BLE's drive mode, temp, or keep_awake (C4),
        // nor pass validate_begin_frame / validate_config_commit while BLE owns the lease.
        net.select_drive_mode(Some(0));
        net.set_temperature_c(-5);
        net.set_keep_awake(true);
        assert!(net.validate_begin_frame(disp, None).is_err());
        assert!(!net.validate_config_commit(&[]));
        assert_eq!(poll_once(net.begin_frame(disp, None)), Some(Err(())));

        // Verify BLE's settings were untouched.
        let inner = unsafe { &*pool.sink.get() };
        assert_eq!(inner.drive_mode, Some(3));
        assert_eq!(inner.temp_c, 21);
        assert!(!inner.keep_awake);
        assert!(inner.rail_on);

        // Simulate cancelled `refresh` (dropped mid-await): lease must remain held by BLE
        // until BLE runs `abort()` so the rail is guaranteed to power off under ownership.
        assert_eq!(poll_once(ble.refresh(RefreshMode::Fast)), None);
        assert!(net.validate_begin_frame(disp, None).is_err());
        assert_eq!(poll_once(ble.abort()), Some(()));

        let inner = unsafe { &*pool.sink.get() };
        assert!(!inner.rail_on);
        assert_eq!(inner.aborts, 1);

        // Now IP transport can acquire cleanly.
        assert_eq!(poll_once(net.begin_frame(disp, None)), Some(Ok(())));
        assert_eq!(poll_once(net.refresh(RefreshMode::Full)), Some(Ok(())));
    }
}

#[cfg(all(kani, target_has_atomic = "8"))]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn proof_exclusive_owner_lease_mutual_exclusion_and_drop() {
        let tag_a: u8 = kani::any();
        let tag_b: u8 = kani::any();
        let early_drop: bool = kani::any();
        kani::assume(tag_a != 0 && tag_b != 0 && tag_a != tag_b);

        let owner = ExclusiveOwner::new();
        assert!(owner.try_acquire(0).is_none());

        {
            let lease_a = owner.try_acquire(tag_a).expect("initial acquire succeeds");
            assert!(lease_a.tag() == tag_a);
            assert!(owner.current_owner() == tag_a);
            assert!(owner.is_available_for(tag_a));
            assert!(!owner.is_available_for(tag_b));
            // Competing and duplicate acquires fail while lease is live.
            assert!(owner.try_acquire(tag_b).is_none());
            assert!(owner.try_acquire(tag_a).is_none());
            if early_drop {
                drop(lease_a);
            } else {
                lease_a.release();
            }
        }

        assert!(owner.current_owner() == 0);
        let lease_b = owner
            .try_acquire(tag_b)
            .expect("rival transport acquires after release");
        assert!(owner.current_owner() == tag_b);
        drop(lease_b);
        assert!(owner.current_owner() == 0);
        kani::cover!(early_drop);
        kani::cover!(!early_drop);
    }
}
