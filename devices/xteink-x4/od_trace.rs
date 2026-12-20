//! X4 diagnostics compiled into the temporary HAL. No allocations or I/O on wake.
use core::cell::RefCell;
use critical_section::Mutex;

const CAPACITY: usize = 1024;
const LONG_US: u32 = 500_000;
const CONNECT: u16 = 1;
const DISCONNECT: u16 = 2;
const REFRESH: u16 = 3;

/// Completed observation window. The calibration at its end predicts the next window.
#[derive(Clone, Copy, Default)]
pub struct Window {
    /// Monotonic timestamps and raw RTC periods (microseconds in Q19).
    pub start_ms: u32,
    /// End of window.
    pub end_ms: u32,
    /// Period used before refresh.
    pub old: u32,
    /// Measured period, zero on failure or link boundary.
    pub new: u32,
    /// Time between starting calibration and checking it after ADC work.
    pub refresh_us: u32,
    /// Smallest and largest predicted wake minus phase 3 completion.
    pub min_lead: i32,
    /// Largest signed lead.
    pub max_lead: i32,
    /// Minimum restored MAC to phase 3 entry time.
    pub min_gap: u32,
    /// Maximum duration of phase 3.
    pub max_sync: u32,
    /// Controller duration for the minimum lead.
    pub sleep_us: u32,
    /// Selected guard for the minimum lead.
    pub guard_us: u32,
    /// Calibration age at minimum lead. MAX means no refresh yet.
    pub age_ms: u32,
    /// Reason the window ended.
    pub reason: u16,
    /// Long controller sleeps with a MAC restore.
    pub samples: u16,
    /// Samples with the short guard.
    pub short: u16,
    /// Samples with negative lead.
    pub negative: u16,
    /// Long controller sleeps with no observed host sleep exit.
    pub missing: u16,
    /// Long sleeps interrupted by an HCI wake request.
    pub interrupted: u16,
    /// Battery samples before advertisement quantization.
    pub battery_count: u16,
    /// Minimum measured voltage in mV.
    pub battery_min: u16,
    /// Maximum measured voltage in mV.
    pub battery_max: u16,
    /// Most recent measured voltage in mV.
    pub battery_last: u16,
}

const EMPTY: Window = Window {
    start_ms: 0,
    end_ms: 0,
    old: 0,
    new: 0,
    refresh_us: 0,
    min_lead: i32::MAX,
    max_lead: i32::MIN,
    min_gap: u32::MAX,
    max_sync: 0,
    sleep_us: 0,
    guard_us: 0,
    age_ms: u32::MAX,
    reason: 0,
    samples: 0,
    short: 0,
    negative: 0,
    missing: 0,
    interrupted: 0,
    battery_count: 0,
    battery_min: u16::MAX,
    battery_max: 0,
    battery_last: 0,
};

/// All-zero sentinel for unused ring slots so `TRACE.windows` lives in `.bss`
/// instead of inflating flash `.data` by 68 KB. Every slot is fully overwritten
/// in `close()` before `trace.next` advances past it.
const ZERO_WINDOW: Window = Window {
    start_ms: 0,
    end_ms: 0,
    old: 0,
    new: 0,
    refresh_us: 0,
    min_lead: 0,
    max_lead: 0,
    min_gap: 0,
    max_sync: 0,
    sleep_us: 0,
    guard_us: 0,
    age_ms: 0,
    reason: 0,
    samples: 0,
    short: 0,
    negative: 0,
    missing: 0,
    interrupted: 0,
    battery_count: 0,
    battery_min: 0,
    battery_max: 0,
    battery_last: 0,
};

struct Trace {
    current: Window,
    next: u32,
    snapshot: u32,
    boot: u32,
    refreshed: Option<u32>,
}

/// Separate zero-initialized ring storage so the 68 KB buffer lives in `.bss`
/// instead of inflating flash `.data`.
static WINDOWS: Mutex<RefCell<[Window; CAPACITY]>> =
    Mutex::new(RefCell::new([ZERO_WINDOW; CAPACITY]));

static TRACE: Mutex<RefCell<Trace>> = Mutex::new(RefCell::new(Trace {
    current: EMPTY,
    next: 0,
    snapshot: 0,
    boot: 0,
    refreshed: None,
}));

/// HAL monotonic time for correlating a page with the host.
pub fn millis() -> u32 {
    crate::time::Instant::now()
        .duration_since_epoch()
        .as_millis() as u32
}

fn close(reason: u16, old: u32, new: u32, refresh_us: u32, boot: u32) {
    critical_section::with(|cs| {
        let mut trace = TRACE.borrow(cs).borrow_mut();
        let mut windows = WINDOWS.borrow(cs).borrow_mut();
        let end_ms = millis();
        let idx = trace.next as usize % CAPACITY;
        windows[idx] = Window {
            end_ms,
            reason,
            old,
            new,
            refresh_us,
            ..trace.current
        };
        trace.next += 1;
        trace.current = Window {
            start_ms: end_ms,
            ..EMPTY
        };
        if reason == REFRESH && new != 0 {
            trace.refreshed = Some(end_ms);
        }
        if reason == CONNECT {
            trace.snapshot = trace.next;
            if trace.boot == 0 {
                trace.boot = boot.max(1);
            }
        }
    });
}

/// Freeze the high water mark before diagnostic traffic on a new link.
pub fn link(connected: bool) {
    let boot = if connected {
        crate::rng::Rng::new().random()
    } else {
        0
    };
    close(if connected { CONNECT } else { DISCONNECT }, 0, 0, 0, boot);
}

pub(super) fn calibration(old: u32, new: u32, refresh_us: u32) {
    close(REFRESH, old, new, refresh_us, 0);
}

/// Fixed snapshot bounds. Read one row at a time to limit IRQ masking.
pub fn bounds() -> (u32, u32, u32) {
    critical_section::with(|cs| {
        let t = TRACE.borrow(cs).borrow();
        (t.boot, t.next.saturating_sub(CAPACITY as u32), t.snapshot)
    })
}

/// Fetch an immutable completed row by sequence.
pub fn read(seq: u32) -> Option<Window> {
    critical_section::with(|cs| {
        let t = TRACE.borrow(cs).borrow();
        let windows = WINDOWS.borrow(cs).borrow();
        (seq < t.snapshot && t.next - seq <= CAPACITY as u32)
            .then(|| windows[seq as usize % CAPACITY])
    })
}

/// Record only long controller sleeps. HCI requests can end them early.
pub fn controller(sleep_us: u32, guard_us: u32, lead: i32, gap: Option<u32>, sync: u32, hci: bool) {
    if sleep_us < LONG_US {
        return;
    }
    critical_section::with(|cs| {
        let mut trace = TRACE.borrow(cs).borrow_mut();
        let refreshed = trace.refreshed;
        let w = &mut trace.current;
        if hci {
            w.interrupted = w.interrupted.saturating_add(1);
            return;
        }
        let Some(gap) = gap else {
            w.missing = w.missing.saturating_add(1);
            return;
        };
        w.samples = w.samples.saturating_add(1);
        let stock_guard_us = ((u64::from(sleep_us) * 7) / 100) as u32;
        if guard_us < stock_guard_us {
            w.short = w.short.saturating_add(1);
        }
        if lead < 0 {
            w.negative = w.negative.saturating_add(1);
        }
        w.min_gap = w.min_gap.min(gap);
        w.max_sync = w.max_sync.max(sync);
        w.max_lead = w.max_lead.max(lead);
        if lead < w.min_lead {
            w.min_lead = lead;
            w.sleep_us = sleep_us;
            w.guard_us = guard_us;
            w.age_ms = refreshed.map_or(u32::MAX, |at| millis().wrapping_sub(at));
        }
    });
}

/// Account for the periodic battery sample without another ADC conversion.
pub fn battery(mv: u16) {
    critical_section::with(|cs| {
        let mut t = TRACE.borrow(cs).borrow_mut();
        let w = &mut t.current;
        w.battery_count = w.battery_count.saturating_add(1);
        w.battery_min = w.battery_min.min(mv);
        w.battery_max = w.battery_max.max(mv);
        w.battery_last = mv;
    });
}
