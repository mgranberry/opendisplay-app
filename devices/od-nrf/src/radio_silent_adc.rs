//! Radio-silent nRF52840 SAADC battery sampling via an MPSL timeslot (`OD-187`).
//!
//! Requests a short (`1,500 µs`) normal-priority MPSL earliest timeslot so the 8-sample
//! SAADC burst (`< 350 µs`) executes with zero concurrent BLE or 802.15.4 TX/RX load sag.
//! Preserves [`DormantSaadc`] low-power discipline (`SAADC.ENABLE = 0`, `CH[0].PSELP = Nc`)
//! and closes the MPSL timeslot session via `OnDrop` even on future cancellation.

use core::cell::RefCell;
use core::future::poll_fn;
use core::sync::atomic::{compiler_fence, Ordering};
use core::task::Poll;

use embassy_nrf::pac;
use embassy_sync::blocking_mutex::raw::RawMutex;
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::waitqueue::WakerRegistration;
use nrf_mpsl::{raw, Error as MpslError, MultiprotocolServiceLayer, RetVal};

use crate::adc::{raw_12bit_gain1_6_to_mv, DormantSaadc, SAADC_AVG_SAMPLES};

/// Requested MPSL timeslot length (µs) for the 8-sample SAADC burst (`< 350 µs` actual).
const TIMESLOT_LENGTH_US: u32 = 1_500;
/// Normal-priority earliest-timeslot timeout (µs).
const TIMESLOT_TIMEOUT_US: u32 = 30_000;

/// Result of a battery SAADC measurement indicating whether it was taken in a
/// guaranteed radio-silent MPSL timeslot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RadioSilentSample {
    /// Averaged calibrated ADC pin voltage (mV), before external divider scaling.
    pub pin_mv: u16,
    /// `true` when sampled inside a granted MPSL radio-silent timeslot; `false` when
    /// fallen back to normal asynchronous SAADC under RF saturation.
    pub radio_silent: bool,
}

/// Error returned when an MPSL radio-silent SAADC timeslot could not be granted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RadioSilentAdcError {
    Busy,
    Blocked,
    Mpsl(MpslError),
}

struct IrqFreeRawMutex;

// SAFETY: `cortex_m::interrupt::free` masks all configurable interrupts on this
// single-core Cortex-M4F for the duration of the closure.
unsafe impl RawMutex for IrqFreeRawMutex {
    const INIT: Self = IrqFreeRawMutex;

    fn lock<R>(&self, f: impl FnOnce() -> R) -> R {
        cortex_m::interrupt::free(|_| f())
    }
}

struct InnerState {
    in_use: bool,
    active_session: Option<u8>,
    closing_sessions: u8,
    result: Option<Result<u16, RadioSilentAdcError>>,
    waker: WakerRegistration,
    dma_sample: i16,
    timeslot_request: raw::mpsl_timeslot_request_t,
    return_param: raw::mpsl_timeslot_signal_return_param_t,
}

// SAFETY: `InnerState` is only accessed under `IrqFreeRawMutex` (`PRIMASK`).
unsafe impl Send for InnerState {}
unsafe impl Sync for InnerState {}

struct State {
    inner: Mutex<IrqFreeRawMutex, RefCell<InnerState>>,
}

impl State {
    const fn new() -> Self {
        Self {
            inner: Mutex::new(RefCell::new(InnerState {
                in_use: false,
                active_session: None,
                closing_sessions: 0,
                result: None,
                waker: WakerRegistration::new(),
                dma_sample: 0,
                timeslot_request: raw::mpsl_timeslot_request_t {
                    request_type: raw::MPSL_TIMESLOT_REQ_TYPE_EARLIEST as u8,
                    params: raw::mpsl_timeslot_request_t__bindgen_ty_1 {
                        earliest: raw::mpsl_timeslot_request_earliest_t {
                            hfclk: raw::MPSL_TIMESLOT_HFCLK_CFG_NO_GUARANTEE as u8,
                            priority: raw::MPSL_TIMESLOT_PRIORITY_NORMAL as u8,
                            length_us: TIMESLOT_LENGTH_US,
                            timeout_us: TIMESLOT_TIMEOUT_US,
                        },
                    },
                },
                return_param: raw::mpsl_timeslot_signal_return_param_t {
                    callback_action: raw::MPSL_TIMESLOT_SIGNAL_ACTION_END as u8,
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

static STATE: State = State::new();

struct OnDrop<F: FnOnce()> {
    f: Option<F>,
}

impl<F: FnOnce()> OnDrop<F> {
    fn new(f: F) -> Self {
        Self { f: Some(f) }
    }
}

impl<F: FnOnce()> Drop for OnDrop<F> {
    fn drop(&mut self) {
        if let Some(f) = self.f.take() {
            f();
        }
    }
}

/// Perform an 8-sample synchronous SAADC EasyDMA burst into `sample_slot` while
/// `SAADC` is already woken by `DormantSaadc::wake()`.
fn sample_saadc_burst_mv(sample_slot: *mut i16) -> u16 {
    let r = pac::SAADC;
    r.result().ptr().write_value(sample_slot as u32);
    r.result().maxcnt().write(|w| w.set_maxcnt(1));

    let mut sum: i32 = 0;
    for _ in 0..SAADC_AVG_SAMPLES {
        r.events_end().write_value(0);
        r.events_started().write_value(0);
        compiler_fence(Ordering::SeqCst);
        r.tasks_start().write_value(1);
        while r.events_started().read() == 0 {}
        r.tasks_sample().write_value(1);
        while r.events_end().read() == 0 {}
        compiler_fence(Ordering::SeqCst);
        // SAFETY: `sample_slot` points into static `STATE.inner.dma_sample`, written by SAADC EasyDMA.
        let raw = unsafe { core::ptr::read_volatile(sample_slot) };
        sum = sum.saturating_add(i32::from(raw.max(0)));
    }
    r.events_end().write_value(0);
    r.events_started().write_value(0);
    raw_12bit_gain1_6_to_mv((sum / SAADC_AVG_SAMPLES as i32) as i16)
}

unsafe extern "C" fn timeslot_adc_callback(
    session_id: u8,
    signal: u32,
) -> *mut raw::mpsl_timeslot_signal_return_param_t {
    match signal {
        raw::MPSL_TIMESLOT_SIGNAL_START => {
            let dma_ptr = STATE.with_inner(|state| {
                if state.active_session != Some(session_id) || !pac::SAADC.enable().read().enable()
                {
                    state.return_param.callback_action = raw::MPSL_TIMESLOT_SIGNAL_ACTION_END as u8;
                    return Err(&mut state.return_param as *mut _);
                }
                Ok(core::ptr::addr_of_mut!(state.dma_sample))
            });
            let dma_ptr = match dma_ptr {
                Ok(p) => p,
                Err(ret) => return ret,
            };
            let pin_mv = sample_saadc_burst_mv(dma_ptr);
            STATE.with_inner(|state| {
                state.result = Some(Ok(pin_mv));
                state.return_param.callback_action = raw::MPSL_TIMESLOT_SIGNAL_ACTION_END as u8;
                state.waker.wake();
                &mut state.return_param as *mut _
            })
        }
        raw::MPSL_TIMESLOT_SIGNAL_CANCELLED | raw::MPSL_TIMESLOT_SIGNAL_BLOCKED => {
            STATE.with_inner(|state| {
                if state.active_session == Some(session_id) {
                    state.result = Some(Err(RadioSilentAdcError::Blocked));
                    state.waker.wake();
                }
            });
            core::ptr::null_mut()
        }
        raw::MPSL_TIMESLOT_SIGNAL_SESSION_CLOSED => {
            STATE.with_inner(|state| {
                if state.active_session == Some(session_id) {
                    state.active_session = None;
                }
                state.closing_sessions = state.closing_sessions.saturating_sub(1);
                if state.closing_sessions == 0 && state.active_session.is_none() {
                    state.in_use = false;
                }
                state.waker.wake();
            });
            core::ptr::null_mut()
        }
        _ => core::ptr::null_mut(),
    }
}

/// Attempt to sample `saadc` inside a guaranteed radio-silent MPSL timeslot.
///
/// Any switched voltage divider must already be enabled and settled before calling.
/// `saadc` is woken for the duration of the timeslot and unconditionally returned to
/// dormant state (`ENABLE = 0`, `CH[0].PSELP = Nc`) on return or future cancellation.
pub async fn try_read_pin_mv_radio_silent(
    _mpsl: &MultiprotocolServiceLayer<'_>,
    saadc: &mut DormantSaadc<'_>,
) -> Result<u16, RadioSilentAdcError> {
    let acquired = STATE.with_inner(|state| {
        if state.in_use || state.active_session.is_some() || state.closing_sessions > 0 {
            false
        } else {
            state.in_use = true;
            state.result = None;
            true
        }
    });
    if !acquired {
        return Err(RadioSilentAdcError::Busy);
    }

    // `_active_saadc` is declared before `_close_guard` so `_close_guard` runs first on drop,
    // clearing `active_session = None` and closing the MPSL session before SAADC goes dormant.
    let _active_saadc = saadc.wake();

    let mut session_id: raw::mpsl_timeslot_session_id_t = 0;
    // SAFETY: `timeslot_adc_callback` is a valid `extern "C"` callback and `session_id` is valid.
    let open_ret =
        unsafe { raw::mpsl_timeslot_session_open(Some(timeslot_adc_callback), &mut session_id) };
    if let Err(err) = RetVal::new(open_ret).to_result() {
        STATE.with_inner(|state| state.in_use = false);
        return Err(RadioSilentAdcError::Mpsl(err));
    }

    STATE.with_inner(|state| {
        state.active_session = Some(session_id);
    });

    let _close_guard = OnDrop::new(move || {
        // Clear `active_session` and pre-increment `closing_sessions` *before* calling
        // `mpsl_timeslot_session_close`: when the session is idle or requested (`state` 1 or 2),
        // `libmpsl` invokes `timeslot_adc_callback(..., MPSL_TIMESLOT_SIGNAL_SESSION_CLOSED)`
        // synchronously inside `mpsl_timeslot_session_close` before returning `0`.
        STATE.with_inner(|state| {
            if state.active_session == Some(session_id) {
                state.active_session = None;
            }
            state.closing_sessions = state.closing_sessions.saturating_add(1);
        });
        // SAFETY: `session_id` was opened above and is closed at most once; called outside
        // `STATE.with_inner` so synchronous `SIGNAL_SESSION_CLOSED` never re-borrows `RefCell`.
        let close_ret = unsafe { raw::mpsl_timeslot_session_close(session_id) };
        if close_ret != 0 {
            STATE.with_inner(|state| {
                state.closing_sessions = state.closing_sessions.saturating_sub(1);
                if state.closing_sessions == 0 && state.active_session.is_none() {
                    state.in_use = false;
                }
            });
        }
    });

    let req_ptr = STATE.with_inner(|state| core::ptr::from_ref(&state.timeslot_request));
    // SAFETY: `req_ptr` points into static `STATE` and remains valid for the session lifetime.
    let req_ret = unsafe { raw::mpsl_timeslot_request(session_id, req_ptr) };
    if let Err(err) = RetVal::new(req_ret).to_result() {
        return Err(RadioSilentAdcError::Mpsl(err));
    }

    poll_fn(|cx| {
        STATE.with_inner(|state| {
            if let Some(res) = state.result.take() {
                Poll::Ready(res)
            } else {
                state.waker.register(cx.waker());
                Poll::Pending
            }
        })
    })
    .await
}

/// Sample `saadc` inside a radio-silent MPSL timeslot when possible, falling back to
/// regular asynchronous SAADC (`radio_silent = false`) if MPSL timeslot grant is blocked
/// under heavy RF saturation.
pub async fn read_pin_mv_prefer_radio_silent(
    mpsl: &MultiprotocolServiceLayer<'_>,
    saadc: &mut DormantSaadc<'_>,
) -> RadioSilentSample {
    match try_read_pin_mv_radio_silent(mpsl, saadc).await {
        Ok(pin_mv) => RadioSilentSample {
            pin_mv,
            radio_silent: true,
        },
        Err(_) => RadioSilentSample {
            pin_mv: crate::adc::read_pin_mv(saadc).await,
            radio_silent: false,
        },
    }
}
