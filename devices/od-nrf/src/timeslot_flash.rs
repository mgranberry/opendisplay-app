//! Workaround for `nrf-mpsl 0.4.0` `flash.rs` (`TimeslotRawMutex` `RefCell`
//! re-entrancy panic + un-restored `NVMC.CONFIG = Wen` across multi-slot writes).
//!
//! In `nrf-mpsl 0.4.0`, `TimeslotRawMutex` only masks `Interrupt::TIMER0`,
//! leaving `RTC0` (P0, delivers `MPSL_TIMESLOT_SIGNAL_START`) and `SWI0_EGU0`
//! (P4, delivers `SIGNAL_BLOCKED`/`SIGNAL_CANCELLED`/`SIGNAL_SESSION_CLOSED`)
//! unmasked while `STATE.with_inner()` holds `RefCell::borrow_mut()`. Under
//! weak-signal BLE retransmissions, `RTC0` preempts thread-mode `do_op()` or
//! `SWI0_EGU0` and panics with `core::cell::panic_already_borrowed`.
//!
//! This module implements the exact same nRF52 MPSL timeslot flash driver with:
//! 1. `op.perform(...)` moved *outside* `STATE.with_inner()`, keeping the flash loop
//!    outside the metadata lock so `cortex_m::interrupt::free` (`PRIMASK`) safely
//!    excludes `RTC0`, `TIMER0`, `RADIO`, and any low-priority `SWI`/`EGU` IRQ
//!    without stalling MPSL radio timing.
//! 2. Unconditional `flash_enable_read()` (`NVMC.CONFIG = Ren`) on both
//!    `ControlFlow::Continue` and `ControlFlow::Break` so flash is never left
//!    write-enabled between multi-slot page writes.
//!
//! Remove once upstream `nrf-mpsl` ships the equivalent fix.

use core::cell::RefCell;
use core::future::poll_fn;
use core::ops::ControlFlow;
use core::slice;
use core::task::Poll;

use embassy_nrf::nvmc::{FLASH_SIZE, PAGE_SIZE};
use embassy_nrf::pac;
use embassy_nrf::pac::nvmc::vals::Wen;
use embassy_nrf::peripherals::NVMC;
use embassy_nrf::Peri;
use embassy_sync::blocking_mutex::raw::RawMutex;
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::waitqueue::WakerRegistration;
use embedded_storage::nor_flash::{ErrorType, NorFlashError, NorFlashErrorKind};
use nrf_mpsl::{raw, Error as MpslError, MultiprotocolServiceLayer, RetVal};

/// Masks all configurable exceptions (`PRIMASK`) for the
/// `InnerState` metadata swaps. Never held across `FlashOp::perform()`.
struct IrqFreeRawMutex;

unsafe impl RawMutex for IrqFreeRawMutex {
    const INIT: Self = IrqFreeRawMutex;

    fn lock<R>(&self, f: impl FnOnce() -> R) -> R {
        cortex_m::interrupt::free(|_| f())
    }
}

/// Error type for MPSL timeslot flash operations.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum TimeslotFlashError {
    Mpsl(MpslError),
    OutOfBounds,
    Unaligned,
}

impl From<MpslError> for TimeslotFlashError {
    fn from(err: MpslError) -> Self {
        Self::Mpsl(err)
    }
}

impl NorFlashError for TimeslotFlashError {
    fn kind(&self) -> NorFlashErrorKind {
        match self {
            Self::Mpsl(_) => NorFlashErrorKind::Other,
            Self::OutOfBounds => NorFlashErrorKind::OutOfBounds,
            Self::Unaligned => NorFlashErrorKind::NotAligned,
        }
    }
}

/// nRF52 internal flash driver backed by MPSL radio timeslots.
pub struct TimeslotFlash<'d> {
    _mpsl: &'d MultiprotocolServiceLayer<'d>,
    _p: Peri<'d, NVMC>,
}

struct State {
    inner: Mutex<IrqFreeRawMutex, RefCell<InnerState>>,
}

/// Driver-owned write staging buffer so `FlashOp::Write` never stores a raw
/// pointer to caller-owned memory inside global `STATE` (remains sound even if
/// the caller calls `core::mem::forget` on the `write()` future).
/// 512 B (128 words × 41 us ≈ 5.2 ms) fits comfortably inside one 7.5 ms slot.
const WRITE_STAGE_LEN: usize = 512;

struct InnerState {
    taken: bool,
    active_session: Option<u8>,
    operation: FlashOp,
    write_buf: [u8; WRITE_STAGE_LEN],
    slot_duration_us: u32,
    waker: WakerRegistration,
    result: Option<Result<(), TimeslotFlashError>>,
    timeslot_request: raw::mpsl_timeslot_request_t,
    return_param: raw::mpsl_timeslot_signal_return_param_t,
}

// SAFETY: `InnerState` is only accessed through `IrqFreeRawMutex` (`PRIMASK`)
// and owns its `write_buf` outright; it holds no pointers into caller memory.
unsafe impl Send for InnerState {}
unsafe impl Sync for InnerState {}

enum FlashOp {
    None,
    Erase {
        address: u32,
        elapsed: u32,
        to: u32,
    },
    Write {
        dest_addr: u32,
        buf_offset: usize,
        words: u32,
    },
}

struct OnDrop<F: FnOnce()> {
    f: Option<F>,
}

impl<F: FnOnce()> OnDrop<F> {
    fn new(f: F) -> Self {
        Self { f: Some(f) }
    }

    fn defuse(mut self) {
        self.f = None;
    }
}

impl<F: FnOnce()> Drop for OnDrop<F> {
    fn drop(&mut self) {
        if let Some(f) = self.f.take() {
            f();
        }
    }
}

const TIMESLOT_FLASH_HFCLK_CFG: u8 = raw::MPSL_TIMESLOT_HFCLK_CFG_NO_GUARANTEE as u8;
const TIMESLOT_FLASH_PRIORITY: u8 = raw::MPSL_TIMESLOT_PRIORITY_NORMAL as u8;
const TIMESLOT_TIMEOUT_PRIORITY_NORMAL_US: u32 = 30_000;
const TIMESLOT_SLACK_US: u32 = 1_000;

const ERASE_PAGE_DURATION_US: u32 = 85_000;
const ERASE_PARTIAL_PAGE_DURATION_MS: u32 = 10;
const ERASE_PARTIAL_PAGE_DURATION_US: u32 = ERASE_PARTIAL_PAGE_DURATION_MS * 1_000;
const WRITE_WORD_DURATION_US: u32 = 41;

const WORD_SIZE: usize = core::mem::size_of::<u32>();
const FLASH_WRITE_SIZE: usize = WORD_SIZE;

const TIMESLOT_LENGTH_ERASE_US: u32 = ERASE_PARTIAL_PAGE_DURATION_US;
const TIMESLOT_LENGTH_WRITE_US: u32 = 7_500;

static STATE: State = State::new();

impl State {
    const fn new() -> Self {
        Self {
            inner: Mutex::new(RefCell::new(InnerState {
                taken: false,
                active_session: None,
                operation: FlashOp::None,
                write_buf: [0u8; WRITE_STAGE_LEN],
                slot_duration_us: 0,
                waker: WakerRegistration::new(),
                result: None,
                timeslot_request: raw::mpsl_timeslot_request_t {
                    request_type: raw::MPSL_TIMESLOT_REQ_TYPE_EARLIEST as u8,
                    params: raw::mpsl_timeslot_request_t__bindgen_ty_1 {
                        earliest: raw::mpsl_timeslot_request_earliest_t {
                            hfclk: TIMESLOT_FLASH_HFCLK_CFG,
                            priority: TIMESLOT_FLASH_PRIORITY,
                            length_us: 0,
                            timeout_us: TIMESLOT_TIMEOUT_PRIORITY_NORMAL_US,
                        },
                    },
                },
                return_param: raw::mpsl_timeslot_signal_return_param_t {
                    callback_action: 0,
                    params: raw::mpsl_timeslot_signal_return_param_t__bindgen_ty_1 {
                        request:
                            raw::mpsl_timeslot_signal_return_param_t__bindgen_ty_1__bindgen_ty_1 {
                                p_next: core::ptr::null_mut(),
                            },
                    },
                },
            })),
        }
    }

    fn with_inner<F: FnOnce(&mut InnerState) -> R, R>(&self, f: F) -> R {
        self.inner.lock(|inner| {
            let mut inner = inner.borrow_mut();
            f(&mut inner)
        })
    }
}

fn flash_enable_read() {
    let p = pac::NVMC;
    p.config().write(|w| w.set_wen(Wen::Ren));
    while !p.ready().read().ready() {}
}

impl FlashOp {
    fn erase<F: Fn() -> u32>(
        get_time: F,
        slot_duration_us: u32,
        elapsed: &mut u32,
        address: &mut u32,
        to: u32,
    ) -> ControlFlow<()> {
        let p = pac::NVMC;
        loop {
            p.config().write(|w| w.set_wen(Wen::Een));
            p.erasepagepartialcfg()
                .write(|w| w.0 = ERASE_PARTIAL_PAGE_DURATION_MS);
            while !p.ready().read().ready() {}

            p.erasepagepartial().write_value(*address);
            while !p.ready().read().ready() {}
            p.config().write(|w| w.set_wen(Wen::Ren));

            *elapsed += ERASE_PARTIAL_PAGE_DURATION_US;
            if *elapsed > ERASE_PAGE_DURATION_US {
                *elapsed = 0;
                *address += PAGE_SIZE as u32;
                if *address >= to {
                    return ControlFlow::Break(());
                }
            }
            if get_time() + ERASE_PARTIAL_PAGE_DURATION_US >= slot_duration_us {
                return ControlFlow::Continue(());
            }
        }
    }

    fn perform<F: Fn() -> u32>(
        &mut self,
        write_buf: &[u8; WRITE_STAGE_LEN],
        get_time: F,
        slot_duration_us: u32,
    ) -> ControlFlow<()> {
        match self {
            Self::Erase {
                elapsed,
                address,
                to,
            } => {
                if *address >= *to {
                    return ControlFlow::Break(());
                }
                Self::erase(get_time, slot_duration_us, elapsed, address, *to)
            }
            Self::Write {
                dest_addr,
                buf_offset,
                words,
            } => {
                let p = pac::NVMC;
                let mut i = 0usize;
                if *words > 0 {
                    p.config().write(|w| w.set_wen(Wen::Wen));
                    while !p.ready().read().ready() {}
                    loop {
                        let byte_off = *buf_offset + i * WORD_SIZE;
                        let word = u32::from_ne_bytes([
                            write_buf[byte_off],
                            write_buf[byte_off + 1],
                            write_buf[byte_off + 2],
                            write_buf[byte_off + 3],
                        ]);
                        let target = (*dest_addr + (i * WORD_SIZE) as u32) as *mut u32;
                        // SAFETY: caller validated non-zero 4-byte-aligned flash bounds.
                        unsafe {
                            core::ptr::write_volatile(target, word);
                        }
                        while !p.ready().read().ready() {}
                        i += 1;
                        if get_time() + WRITE_WORD_DURATION_US >= slot_duration_us
                            || (i as u32) >= *words
                        {
                            break;
                        }
                    }
                }

                *buf_offset += i * WORD_SIZE;
                *dest_addr += (i * WORD_SIZE) as u32;
                *words -= i as u32;

                if *words == 0 {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            }
            Self::None => ControlFlow::Break(()),
        }
    }
}

unsafe extern "C" fn timeslot_session_callback(
    session_id: u8,
    signal: u32,
) -> *mut raw::mpsl_timeslot_signal_return_param_t {
    fn get_timeslot_time_us() -> u32 {
        let p = pac::TIMER0;
        p.tasks_capture(0).write_value(1);
        p.cc(0).read()
    }

    match signal {
        raw::MPSL_TIMESLOT_SIGNAL_START => {
            // Take the active operation out of `STATE` before running the flash loop
            // so the flash loop runs outside the PRIMASK critical section.
            // `SIGNAL_START` executes at P0, so neither thread mode nor `SWI0_EGU0`
            // can preempt while `op.perform()` runs.
            let taken = STATE.with_inner(|state| {
                // A failed re-request can leave a result pending until the
                // caller polls again. An idle START must not replace it with Ok.
                if state.active_session != Some(session_id)
                    || matches!(state.operation, FlashOp::None)
                {
                    state.return_param.callback_action = raw::MPSL_TIMESLOT_SIGNAL_ACTION_END as u8;
                    return Err(&mut state.return_param as *mut _);
                }
                Ok((
                    core::mem::replace(&mut state.operation, FlashOp::None),
                    state.slot_duration_us,
                    core::ptr::addr_of!(state.write_buf),
                ))
            });
            let (mut op, slot_duration_us, write_buf_ptr) = match taken {
                Ok(v) => v,
                Err(ret_ptr) => return ret_ptr,
            };
            // SAFETY: `write_buf` lives in static `STATE` and is only overwritten
            // after the active session closes. The P0 callback cannot be
            // preempted by the thread-mode staging code.
            let flow = op.perform(
                unsafe { &*write_buf_ptr },
                get_timeslot_time_us,
                slot_duration_us,
            );
            // Always restore read mode before handing control back to MPSL/BLE radio.
            flash_enable_read();
            STATE.with_inner(|state| {
                match flow {
                    ControlFlow::Continue(()) => {
                        state.operation = op;
                        state.return_param.callback_action =
                            raw::MPSL_TIMESLOT_SIGNAL_ACTION_REQUEST as u8;
                        state.timeslot_request.params.earliest.priority =
                            raw::MPSL_TIMESLOT_PRIORITY_NORMAL as u8;
                        state.timeslot_request.params.earliest.timeout_us =
                            TIMESLOT_TIMEOUT_PRIORITY_NORMAL_US;
                        state.return_param.params.request.p_next = &mut state.timeslot_request;
                    }
                    ControlFlow::Break(()) => {
                        state.result.replace(Ok(()));
                        state.return_param.callback_action =
                            raw::MPSL_TIMESLOT_SIGNAL_ACTION_END as u8;
                        state.waker.wake();
                    }
                }
                &mut state.return_param as *mut _
            })
        }
        raw::MPSL_TIMESLOT_SIGNAL_SESSION_IDLE => core::ptr::null_mut(),
        raw::MPSL_TIMESLOT_SIGNAL_SESSION_CLOSED => {
            STATE.with_inner(|state| {
                if state.active_session == Some(session_id) {
                    state.active_session = None;
                    state.operation = FlashOp::None;
                    state.waker.wake();
                }
            });
            core::ptr::null_mut()
        }
        raw::MPSL_TIMESLOT_SIGNAL_CANCELLED | raw::MPSL_TIMESLOT_SIGNAL_BLOCKED => {
            let request = STATE.with_inner(|state| {
                if state.active_session != Some(session_id)
                    || matches!(state.operation, FlashOp::None)
                {
                    return None;
                }
                state.timeslot_request.params.earliest.priority =
                    raw::MPSL_TIMESLOT_PRIORITY_HIGH as u8;
                state.timeslot_request.params.earliest.timeout_us =
                    raw::MPSL_TIMESLOT_EARLIEST_TIMEOUT_MAX_US;
                Some(core::ptr::from_ref(&state.timeslot_request))
            });
            let Some(request) = request else {
                return core::ptr::null_mut();
            };
            // Call `mpsl_timeslot_request` outside `with_inner` so any immediate
            // synchronous callback delivery cannot re-enter the `RefCell`.
            let ret = unsafe { raw::mpsl_timeslot_request(session_id, request) };
            if let Err(err) = RetVal::new(ret).to_result() {
                STATE.with_inner(|state| {
                    if state.active_session == Some(session_id) {
                        state.operation = FlashOp::None;
                        state.result.replace(Err(TimeslotFlashError::Mpsl(err)));
                        state.waker.wake();
                    }
                });
            }
            core::ptr::null_mut()
        }
        raw::MPSL_TIMESLOT_SIGNAL_OVERSTAYED => {
            flash_enable_read();
            panic!("Used too much of our timeslot");
        }
        _ => core::ptr::null_mut(),
    }
}

impl<'d> TimeslotFlash<'d> {
    /// Take singleton ownership of the internal NVMC flash behind MPSL timeslots.
    pub fn take(_mpsl: &'d MultiprotocolServiceLayer<'d>, _p: Peri<'d, NVMC>) -> Self {
        STATE.with_inner(|state| {
            if state.taken {
                panic!("TimeslotFlash::take() called multiple times.");
            }
            state.taken = true;
        });
        Self { _mpsl, _p }
    }

    /// Reads directly from internal flash (does not require a timeslot).
    /// Rejects address zero to avoid constructing a slice from a null pointer.
    pub fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), TimeslotFlashError> {
        let end = (offset as usize)
            .checked_add(bytes.len())
            .ok_or(TimeslotFlashError::OutOfBounds)?;
        if end > FLASH_SIZE {
            return Err(TimeslotFlashError::OutOfBounds);
        }
        if bytes.is_empty() {
            return Ok(());
        }
        if offset == 0 {
            return Err(TimeslotFlashError::OutOfBounds);
        }
        // SAFETY: `offset..end` is non-zero, non-empty, and within `0..FLASH_SIZE`.
        let flash_data = unsafe { slice::from_raw_parts(offset as *const u8, bytes.len()) };
        bytes.copy_from_slice(flash_data);
        Ok(())
    }

    async fn do_op(
        &mut self,
        slot_duration_us: u32,
        op: FlashOp,
        stage_bytes: Option<&[u8]>,
    ) -> Result<(), TimeslotFlashError> {
        poll_fn(|cx| {
            STATE.with_inner(|state| {
                state.waker.register(cx.waker());
                if state.active_session.is_none() && matches!(state.operation, FlashOp::None) {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            })
        })
        .await;

        let mut session_id: u8 = 0;
        let ret = unsafe {
            raw::mpsl_timeslot_session_open(Some(timeslot_session_callback), &mut session_id)
        };
        RetVal::new(ret).to_result()?;

        let drop_guard = OnDrop::new(|| {
            let _ = unsafe { raw::mpsl_timeslot_session_close(session_id) };
        });

        let request = STATE.with_inner(|state| {
            if let Some(chunk) = stage_bytes {
                state.write_buf[..chunk.len()].copy_from_slice(chunk);
            }
            state.active_session = Some(session_id);
            state.result = None;
            state.operation = op;
            state.slot_duration_us = slot_duration_us;
            state.timeslot_request.request_type = raw::MPSL_TIMESLOT_REQ_TYPE_EARLIEST as u8;
            state.timeslot_request.params.earliest = raw::mpsl_timeslot_request_earliest_t {
                hfclk: TIMESLOT_FLASH_HFCLK_CFG,
                priority: TIMESLOT_FLASH_PRIORITY,
                length_us: slot_duration_us + TIMESLOT_SLACK_US,
                timeout_us: TIMESLOT_TIMEOUT_PRIORITY_NORMAL_US,
            };
            core::ptr::from_ref(&state.timeslot_request)
        });

        let ret = unsafe { raw::mpsl_timeslot_request(session_id, request) };
        RetVal::new(ret).to_result()?;

        poll_fn(|cx| {
            STATE.with_inner(|state| {
                state.waker.register(cx.waker());
                match state.result.take() {
                    Some(result) => Poll::Ready(result),
                    None => Poll::Pending,
                }
            })
        })
        .await?;

        drop_guard.defuse();
        let ret = unsafe { raw::mpsl_timeslot_session_close(session_id) };
        RetVal::new(ret).to_result()?;
        Ok(())
    }

    /// Erases a page-aligned non-zero range of internal flash inside MPSL timeslots.
    pub async fn erase(&mut self, from: u32, to: u32) -> Result<(), TimeslotFlashError> {
        if to < from || to as usize > FLASH_SIZE {
            return Err(TimeslotFlashError::OutOfBounds);
        }
        if from as usize % PAGE_SIZE != 0 || to as usize % PAGE_SIZE != 0 {
            return Err(TimeslotFlashError::Unaligned);
        }
        if from == to {
            return Ok(());
        }
        if from == 0 {
            return Err(TimeslotFlashError::OutOfBounds);
        }
        self.do_op(
            TIMESLOT_LENGTH_ERASE_US,
            FlashOp::Erase {
                address: from,
                elapsed: 0,
                to,
            },
            None,
        )
        .await
    }

    /// Writes a 4-byte-aligned slice to non-zero internal flash inside MPSL timeslots,
    /// staging each chunk in driver-owned memory so forgetting the future cannot dangle.
    pub async fn write(&mut self, offset: u32, data: &[u8]) -> Result<(), TimeslotFlashError> {
        let end = (offset as usize)
            .checked_add(data.len())
            .ok_or(TimeslotFlashError::OutOfBounds)?;
        if end > FLASH_SIZE {
            return Err(TimeslotFlashError::OutOfBounds);
        }
        if offset as usize % FLASH_WRITE_SIZE != 0 || data.len() % FLASH_WRITE_SIZE != 0 {
            return Err(TimeslotFlashError::Unaligned);
        }
        if data.is_empty() {
            return Ok(());
        }
        if offset == 0 {
            return Err(TimeslotFlashError::OutOfBounds);
        }
        let mut cur_offset = offset;
        for chunk in data.chunks(WRITE_STAGE_LEN) {
            let words = (chunk.len() / WORD_SIZE) as u32;
            self.do_op(
                TIMESLOT_LENGTH_WRITE_US,
                FlashOp::Write {
                    dest_addr: cur_offset,
                    buf_offset: 0,
                    words,
                },
                Some(chunk),
            )
            .await?;
            cur_offset += chunk.len() as u32;
        }
        Ok(())
    }
}

impl ErrorType for TimeslotFlash<'_> {
    type Error = TimeslotFlashError;
}

impl embedded_storage_async::nor_flash::MultiwriteNorFlash for TimeslotFlash<'_> {}

impl embedded_storage::nor_flash::ReadNorFlash for TimeslotFlash<'_> {
    const READ_SIZE: usize = 1;

    fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), Self::Error> {
        Self::read(self, offset, bytes)
    }

    fn capacity(&self) -> usize {
        FLASH_SIZE
    }
}

impl embedded_storage_async::nor_flash::ReadNorFlash for TimeslotFlash<'_> {
    const READ_SIZE: usize = 1;

    async fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), Self::Error> {
        Self::read(self, offset, bytes)
    }

    fn capacity(&self) -> usize {
        FLASH_SIZE
    }
}

impl embedded_storage_async::nor_flash::NorFlash for TimeslotFlash<'_> {
    const WRITE_SIZE: usize = FLASH_WRITE_SIZE;
    const ERASE_SIZE: usize = PAGE_SIZE;

    async fn erase(&mut self, from: u32, to: u32) -> Result<(), Self::Error> {
        Self::erase(self, from, to).await
    }

    async fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), Self::Error> {
        Self::write(self, offset, bytes).await
    }
}
