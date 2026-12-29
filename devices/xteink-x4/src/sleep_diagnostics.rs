#[cfg(all(feature = "fast-guard", feature = "sleep-trial"))]
compile_error!("`fast-guard` and `sleep-trial` are mutually exclusive experimental controls");

#[cfg(all(
    feature = "fast-guard",
    any(
        feature = "leak-miso",
        feature = "leak-busy",
        feature = "leak-schedule"
    )
))]
compile_error!(
    "`fast-guard` cannot be combined with fixed-guard leakage controls (`leak-miso` / `leak-busy` / `leak-schedule`)"
);

#[cfg(all(
    feature = "sleep-trial",
    any(
        feature = "leak-miso",
        feature = "leak-busy",
        feature = "leak-schedule"
    )
))]
compile_error!(
    "`sleep-trial` cannot be combined with fixed-guard leakage controls (`leak-miso` / `leak-busy` / `leak-schedule`)"
);

#[cfg(all(
    feature = "leak-schedule",
    any(feature = "leak-miso", feature = "leak-busy")
))]
compile_error!("`leak-schedule` cannot be combined with static `leak-miso` / `leak-busy` features");

use core::cell::Cell;

use embassy_sync::blocking_mutex::{raw::CriticalSectionRawMutex, Mutex};
use embassy_time::{Duration, Instant};
use esp_hal::rtc_cntl::sleep::od_light_sleep_elapsed_us;
use od_device_ble::MSD_EXTRA_DYNAMIC_LEN;

const FRAME_MARKER: [u8; 2] = [b'X', 2];
const REPORT_INTERVAL: Duration = Duration::from_secs(60);
const MAX_U24: u64 = 0xFF_FFFF;

static CONNECTION: Mutex<CriticalSectionRawMutex, Cell<ConnectionTime>> =
    Mutex::new(Cell::new(ConnectionTime {
        started: None,
        completed_us: 0,
    }));
static PAYLOAD: Mutex<CriticalSectionRawMutex, Cell<[u8; MSD_EXTRA_DYNAMIC_LEN]>> =
    Mutex::new(Cell::new([0; MSD_EXTRA_DYNAMIC_LEN]));

#[derive(Clone, Copy)]
struct ConnectionTime {
    started: Option<Instant>,
    completed_us: u64,
}

pub fn ble_connection_changed(connected: bool) {
    esp_hal::rtc_cntl::sleep::od_trace::link(connected);
    #[cfg(feature = "calibrated-guard")]
    esp_radio::ble::set_rc_margin(None);
    let now = Instant::now();
    CONNECTION.lock(|slot| {
        let mut time = slot.get();
        if connected {
            time.started.get_or_insert(now);
        } else if let Some(started) = time.started.take() {
            time.completed_us += now.saturating_duration_since(started).as_micros();
        }
        slot.set(time);
    });
}

fn connected_us(now: Instant) -> u64 {
    CONNECTION.lock(|slot| {
        let time = slot.get();
        time.completed_us
            + time.started.map_or(0, |started| {
                now.saturating_duration_since(started).as_micros()
            })
    })
}

pub fn payload() -> [u8; MSD_EXTRA_DYNAMIC_LEN] {
    PAYLOAD.lock(Cell::get)
}

#[repr(usize)]
pub enum Probe {
    Button,
    Battery,
    Temperature,
}

pub struct Reporter {
    #[cfg(feature = "margin-shadow")]
    shadow: od_device::rtc_margin::Estimator,
    probe_us: [u32; 3],
    peak_cpu_mhz: u8,
    probe_frame: [u8; 10],
    counters: [u32; 24],
    #[cfg(feature = "sleep-trial")]
    trial: Trial,
    #[cfg(feature = "calibrated-guard")]
    clock: od_device::power::SleepClockState,
    #[cfg(feature = "leak-schedule")]
    leak_schedule: od_device::power::LeakageSchedule,
    #[cfg(feature = "leak-schedule")]
    leak_frame: [u8; 10],
    #[cfg(feature = "leak-schedule")]
    leak_gpio7_bits: u8,
    #[cfg(feature = "leak-schedule")]
    leak_gpio6_bits: u8,
    wake: [u8; 10],
    fast: u16,
    detail: [u8; 10],
    boot: Instant,
    last_report: Instant,
    last_light_sleep_us: u32,
    light_sleep_us: u64,
}

impl Reporter {
    pub fn new(
        #[cfg(feature = "calibrated-guard")] clock: od_device::power::SleepClockState,
    ) -> Self {
        let now = Instant::now();
        Self {
            #[cfg(feature = "margin-shadow")]
            shadow: {
                let policy = od_device::rtc_margin::Policy {
                    coverage: od_device::rtc_margin::Coverage::P999,
                    confidence: od_device::rtc_margin::Confidence::C95,
                };
                od_esp32::power::load_retained_margin_estimator(policy)
                    .unwrap_or_else(|| od_device::rtc_margin::Estimator::new(policy))
            },
            probe_us: [0; 3],
            peak_cpu_mhz: 0,
            probe_frame: [0; 10],
            counters: esp_hal::rtc_cntl::sleep::od_counts(),
            #[cfg(feature = "sleep-trial")]
            trial: Trial::default(),
            #[cfg(feature = "calibrated-guard")]
            clock,
            #[cfg(feature = "leak-schedule")]
            leak_schedule: od_device::power::LeakageSchedule::new(
                od_device::power::LeakageSchedule::DEFAULT_STEP_SECS,
            ),
            #[cfg(feature = "leak-schedule")]
            leak_frame: [0; 10],
            #[cfg(feature = "leak-schedule")]
            leak_gpio7_bits: 0,
            #[cfg(feature = "leak-schedule")]
            leak_gpio6_bits: 0,
            wake: [0; 10],
            fast: 0,
            detail: [0; 10],
            boot: now,
            last_report: now,
            last_light_sleep_us: od_light_sleep_elapsed_us(),
            light_sleep_us: 0,
        }
    }

    pub fn record(&mut self, probe: Probe, start: Instant) {
        let elapsed = Instant::now().saturating_duration_since(start).as_micros();
        let total = &mut self.probe_us[probe as usize];
        *total = total.saturating_add(elapsed.min(u32::MAX as u64) as u32);
    }

    pub fn update(&mut self, fast: bool) {
        self.fast = self.fast.saturating_add(fast as u16);
        let cpu_mhz = esp_hal::clock::cpu_clock().as_mhz() as u8;
        self.peak_cpu_mhz = self.peak_cpu_mhz.max(cpu_mhz);
        let now = Instant::now();
        let current_light_sleep_us = od_light_sleep_elapsed_us();
        self.light_sleep_us +=
            u64::from(current_light_sleep_us.wrapping_sub(self.last_light_sleep_us));
        self.last_light_sleep_us = current_light_sleep_us;

        #[cfg(feature = "sleep-trial")]
        self.trial
            .publish(now.saturating_duration_since(self.last_report));
        if self.probe_frame[0] != 0
            && now.saturating_duration_since(self.last_report).as_secs() >= 10
        {
            PAYLOAD.lock(|p| p.set(self.probe_frame));
            self.probe_frame[0] = 0;
        }
        if self.detail[0] != 0 && now.saturating_duration_since(self.last_report).as_secs() >= 20 {
            PAYLOAD.lock(|p| p.set(self.detail));
            self.detail[0] = 0;
        }
        if self.wake[0] != 0 && now.saturating_duration_since(self.last_report).as_secs() >= 40 {
            PAYLOAD.lock(|p| p.set(self.wake));
            self.wake[0] = 0;
        }
        #[cfg(feature = "leak-schedule")]
        if self.leak_frame[0] != 0
            && now.saturating_duration_since(self.last_report).as_secs() >= 50
        {
            PAYLOAD.lock(|p| p.set(self.leak_frame));
            self.leak_frame[0] = 0;
        }
        if now.saturating_duration_since(self.last_report) < REPORT_INTERVAL {
            return;
        }
        #[cfg(feature = "sleep-trial")]
        let window = now.saturating_duration_since(self.last_report);
        self.last_report = now;

        let observed = now.saturating_duration_since(self.boot).as_secs();
        self.probe_frame = [b'P', (observed / 60) as u8, 0, 0, 0, 0, 0, 0, 0, 0];
        for (field, total) in self.probe_frame[2..8]
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .zip(self.probe_us)
        {
            let tenths_ms = (total / 100).min(u16::MAX as u32) as u16;
            *field = tenths_ms.to_le_bytes();
        }
        self.probe_frame[8] = cpu_mhz;
        self.probe_frame[9] = self.peak_cpu_mhz;
        self.peak_cpu_mhz = 0;
        self.probe_us = [0; 3];
        let counts = esp_hal::rtc_cntl::sleep::od_counts();
        let [entries, refused, rejected, ble, timer, bt, gpio, other]: [u32; 8] =
            core::array::from_fn(|i| counts[i].wrapping_sub(self.counters[i]));
        #[cfg(feature = "sleep-trial")]
        {
            let delta = core::array::from_fn(|i| counts[i].wrapping_sub(self.counters[i]));
            self.trial
                .finish(delta, window, self.light_sleep_us, connected_us(now));
        }
        self.counters = counts;
        let [a, b] = (entries as u16).to_le_bytes();
        let [c, d] = (refused as u16).to_le_bytes();
        let [e, f] = (ble as u16).to_le_bytes();
        self.detail = [
            b'E',
            (observed / 60) as u8,
            a,
            b,
            c,
            d,
            e,
            f,
            rejected.min(255) as u8,
            self.fast.min(255) as u8,
        ];
        self.wake = [b'M', (observed / 60) as u8, 0, 0, 0, 0, 0, 0, 0, 0];
        for (dst, n) in self.wake[2..]
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .zip([timer, bt, gpio, other])
        {
            *dst = ((n / 1000).min(u16::MAX as u32) as u16).to_le_bytes();
        }
        #[cfg(feature = "leak-schedule")]
        {
            let trans_s = self.leak_schedule.transition_uptime_s().min(MAX_U24 as u32);
            let [ts0, ts1, ts2, _] = trans_s.to_le_bytes();
            let (boot_id, _, _) = esp_hal::rtc_cntl::sleep::od_trace::bounds();
            let [b0, b1] = (boot_id as u16).to_le_bytes();
            self.leak_frame = [
                b'L',
                self.leak_schedule.current_step(),
                self.leak_schedule.current_arm() as u8,
                self.leak_gpio7_bits,
                self.leak_gpio6_bits,
                ts0,
                ts1,
                ts2,
                b0,
                b1,
            ];
        }
        #[cfg(feature = "sleep-trial")]
        if self.trial.minute <= TRIAL_MINUTES {
            self.probe_frame[0] = 0;
            self.detail[0] = 0;
            self.wake[0] = 0;
        }
        self.fast = 0;
        let slept = (self.light_sleep_us / 1_000_000).min(observed);
        // Four-second units give the 16-bit connected-time counter a three-day range.
        let connected = (connected_us(now) / 4_000_000).min(u64::from(u16::MAX)) as u16;
        let [elapsed0, elapsed1, elapsed2, _] = (observed.min(MAX_U24) as u32).to_le_bytes();
        let [sleep0, sleep1, sleep2, _] = (slept.min(MAX_U24) as u32).to_le_bytes();
        let [ble0, ble1] = connected.to_le_bytes();
        let [kind, version] = FRAME_MARKER;
        PAYLOAD.lock(|slot| {
            slot.set([
                kind, version, elapsed0, elapsed1, elapsed2, sleep0, sleep1, sleep2, ble0, ble1,
            ]);
        });
    }
}

// The first minute includes startup. Compare normal, sparse, guard-aligned,
// short guard twice and normal again. Restore ordinary diagnostics afterwards.
#[cfg(feature = "sleep-trial")]
const SPARSE_TRIAL_POLL_MS: u32 = 5_000;

#[cfg(feature = "sleep-trial")]
const TRIAL_MINUTES: u8 = 7;

#[cfg(feature = "sleep-trial")]
#[derive(Default)]
struct Trial {
    minute: u8,
    frames: [[u8; 10]; 5],
    last_sleep: u64,
    last_connected: u64,
    shifted: u32,
    summary: [u16; 8],
}

#[cfg(feature = "calibrated-guard")]
impl Reporter {
    #[inline]
    pub const fn clock(&self) -> &od_device::power::SleepClockState {
        &self.clock
    }

    pub fn measurement_due(&self) -> bool {
        use od_device::power::SleepClockPolicy;
        self.clock
            .calibration_guard()
            .is_some_and(|guard| guard.is_measurement_due(Instant::now().as_micros()))
            && esp_hal::clock::cpu_clock().as_mhz() == 80
    }

    pub fn begin_measurement(&self) -> Option<esp_hal::clock::OdMeasurement> {
        // BLE headroom is gated by WakeScheduler (HOOK_RC_CAL); double-check
        // CPU clock is 80 MHz before launching the TIMG0 measurement.
        if self.measurement_due() {
            esp_hal::clock::OdMeasurement::start()
        } else {
            None
        }
    }

    pub fn finish_measurement(&mut self, conversion: esp_hal::clock::OdMeasurement) {
        use od_device::power::SleepClockPolicy;
        let (period, elapsed) = conversion.finish();
        if let Some(guard) = self.clock.calibration_guard_mut() {
            guard.record_staged(
                Instant::now().as_micros(),
                esp_hal::rtc_cntl::sleep::od_rtc_generation(),
            );
            od_esp32::power::save_retained_clock_state(self.clock.plan(), Some(period));
        }
        let _old = esp_hal::rtc_cntl::sleep::od_refresh_rtc(period, elapsed);
        #[cfg(feature = "margin-shadow")]
        {
            self.shadow.observe_at(
                esp_hal::rtc_cntl::sleep::od_trace::millis(),
                _old,
                period,
                od_device::rtc_margin::DEFAULT_OBSERVE_MAX_GAP_MS,
            );
            od_esp32::power::save_retained_margin_estimator(&self.shadow);
        }
    }

    #[cfg(feature = "margin-shadow")]
    pub fn dump_shadow(&mut self) {
        let s = self.shadow.estimate();
        esp_println::println!(
            "OD-139 shadow n={} ppm={} fast_ppm={} signed_sum={} squares={}",
            s.samples,
            s.margin_ppm.unwrap_or(70_000),
            s.fast_ppm.unwrap_or(70_000),
            s.signed_sum_ppm,
            s.sum_squares_ppm2
        );
        self.shadow.reset();
    }

    pub fn idle_delay(&mut self, normal: u32, busy: bool) -> u32 {
        #[cfg(feature = "sleep-trial")]
        let idle = !busy && normal == super::BUTTON_SLOW_POLL_MS;
        #[cfg(feature = "sleep-trial")]
        let idle_guard = idle && matches!(self.trial.minute, 4 | 5);
        // Outside sleep-trial, start post-disconnect RC calibration immediately
        // when `!busy` instead of waiting 5 s for `AdaptivePollCadence` boost
        // decay; that installs the fresh calibration during the 3 s fast-adv
        // window before 1 s idle advertising begins.
        #[cfg(not(feature = "sleep-trial"))]
        let idle_guard = !busy;
        #[cfg(feature = "leak-schedule")]
        {
            // Match `od_trace` (`start_ms`/`end_ms`) which uses `esp_hal::time::Instant` since epoch.
            let uptime_s = esp_hal::time::Instant::now()
                .duration_since_epoch()
                .as_secs()
                .min(u64::from(u32::MAX)) as u32;
            if let Some((step, arm)) = self.leak_schedule.maybe_advance(uptime_s, !busy) {
                let (g7, g6) = apply_and_readback_leak_pulls(arm);
                self.leak_gpio7_bits = g7;
                self.leak_gpio6_bits = g6;
                let (boot_id, _, _) = esp_hal::rtc_cntl::sleep::od_trace::bounds();
                esp_println::println!(
                    "OD-139 leak-schedule: boot={} step={} arm={:?} t_s={} gpio7={:#04x} gpio6={:#04x}",
                    boot_id,
                    step,
                    arm,
                    uptime_s,
                    g7,
                    g6,
                );
            }
        }
        let remaining = {
            use od_device::power::SleepClockPolicy;
            self.clock.calibration_guard_mut().and_then(|guard| {
                guard.sync(
                    Instant::now().as_micros(),
                    esp_hal::rtc_cntl::sleep::od_rtc_generation(),
                    idle_guard,
                )
            })
        };
        #[cfg(feature = "fast-guard")]
        let allowance = self.shadow.estimate().fast_ppm;
        #[cfg(not(feature = "fast-guard"))]
        let allowance = Some(10_000);
        let setting = remaining.zip(allowance).map(|(rem_us, ppm)| {
            (
                ppm,
                esp_hal::time::Instant::now() + esp_hal::time::Duration::from_micros(rem_us),
            )
        });
        esp_radio::ble::set_rc_margin(setting);
        #[cfg(feature = "sleep-trial")]
        if idle {
            match self.trial.minute {
                2 => return SPARSE_TRIAL_POLL_MS,
                3 => {
                    // Pull a scheduled sample into the guard, never delay inputs.
                    if let Some(until) = esp_radio::ble::od_until_guard_us().map(|us| us / 1000) {
                        if (100..u64::from(normal) - 3).contains(&until) {
                            self.trial.shifted += 1;
                            return until as u32 + 3;
                        }
                    }
                }
                _ => {}
            }
        }
        normal
    }
}

#[cfg(feature = "sleep-trial")]
impl Trial {
    fn publish(&self, elapsed: Duration) {
        if (1..=TRIAL_MINUTES).contains(&self.minute) {
            if let Some(index) = (elapsed.as_secs() / 10).checked_sub(1) {
                if let Some(frame) = self.frames.get(index as usize) {
                    PAYLOAD.lock(|p| p.set(*frame));
                }
            }
        }
    }

    fn finish(&mut self, d: [u32; 24], elapsed: Duration, sleep: u64, connected: u64) {
        self.minute = self.minute.saturating_add(1);
        let awake = elapsed.as_micros().saturating_sub(sleep - self.last_sleep);
        let link = connected.saturating_sub(self.last_connected);
        self.last_sleep = sleep;
        self.last_connected = connected;
        // All durations are milliseconds. Veto tail ends at controller phase 3.
        for (frame, (tag, fields)) in self.frames.iter_mut().zip([
            (
                b'D',
                [awake as u32 / 1000, d[16] / 1000, d[15], link as u32 / 1000],
            ),
            (b'W', [d[8], d[9], d[10], d[11]]),
            (b'B', [d[12], d[13], d[14], d[2]]),
            (b'H', [d[19], d[20], d[21], d[22]]),
            (b'R', [d[17], d[18], self.shifted, d[23]]),
        ]) {
            frame[0] = tag;
            frame[1] = self.minute;
            for (dst, value) in frame[2..].chunks_exact_mut(2).zip(fields) {
                dst.copy_from_slice(&(value.min(u16::MAX.into()) as u16).to_le_bytes());
            }
        }
        // Repeat idle and trial awake times in later reports so occasional
        // advertisement losses do not erase the comparison.
        if (2..=7).contains(&self.minute) {
            let i = usize::from(self.minute - 2);
            self.summary[i] = (awake / 1000).min(0x7fff) as u16;
            if link > 0 {
                self.summary[i] |= 0x8000;
            }
        }
        self.summary[6] = esp_hal::rtc_cntl::sleep::od_rtc_generation() as u16;
        self.summary[7] = esp_radio::ble::od_short_count().min(u16::MAX.into()) as u16;
        if self.minute >= 5 {
            for (i, frame) in self.frames.iter_mut().enumerate() {
                if i == 1 {
                    continue;
                }
                let half = usize::from(i == 2 || i == 4);
                frame[0] = if half == 0 { b'J' } else { b'K' };
                for (dst, value) in frame[2..]
                    .chunks_exact_mut(2)
                    .zip(&self.summary[half * 4..])
                {
                    dst.copy_from_slice(&value.to_le_bytes());
                }
            }
        }
        self.shifted = 0;
    }
}

/// OD-139 v1. The caller discards the entire scratch buffer on any error.
pub fn page(request: &[u8], out: &mut [u8]) -> Option<usize> {
    use esp_hal::rtc_cntl::sleep::od_trace;
    use od_proto::wire::{WireReader, WireWriter};
    const VERSION: u8 = 1;
    const HEADER: usize = 3 + 5 * 4;
    const ROW: usize = 12 * 4 + 10 * 2;
    let mut r = WireReader::new(request);
    if r.u8().ok()? != VERSION {
        return None;
    }
    let known_boot = r.u32_le().ok()?;
    let cursor = r.u32_le().ok()?;
    if !r.remaining().is_empty() || out.len() < HEADER + ROW {
        return None;
    }
    let (boot, first, end) = od_trace::bounds();
    let start = if known_boot == boot {
        cursor.max(first)
    } else {
        first
    };
    let count = ((out.len() - HEADER) / ROW).min(end.checked_sub(start)? as usize);
    let mut w = WireWriter::new(out);
    w.write(&[
        od_proto::generated::wire_constants::RESP_ACK as u8,
        od_device_ble::CMD_SLEEP_TRACE,
        VERSION,
    ])
    .ok()?;
    for value in [boot, first, start, end, od_trace::millis()] {
        w.u32_le(value).ok()?;
    }
    for offset in 0..count {
        let row = od_trace::read(start.checked_add(offset as u32)?)?;
        for value in [
            row.start_ms,
            row.end_ms,
            row.old,
            row.new,
            row.refresh_us,
            row.min_lead as u32,
            row.max_lead as u32,
            row.min_gap,
            row.max_sync,
            row.sleep_us,
            row.guard_us,
            row.age_ms,
        ] {
            w.u32_le(value).ok()?;
        }
        for value in [
            row.reason,
            row.samples,
            row.short,
            row.negative,
            row.missing,
            row.interrupted,
            row.battery_count,
            row.battery_min,
            row.battery_max,
            row.battery_last,
        ] {
            w.u16_le(value).ok()?;
        }
    }
    Some(w.written().len())
}

#[cfg(feature = "leak-schedule")]
fn pack_io_mux_pad_bits(pin: usize) -> u8 {
    let r = esp_hal::peripherals::IO_MUX::regs().gpio(pin).read();
    u8::from(r.fun_wpu().bit_is_set())
        | (u8::from(r.fun_wpd().bit_is_set()) << 1)
        | (u8::from(r.fun_ie().bit_is_set()) << 2)
        | (u8::from(r.slp_sel().bit_is_set()) << 3)
        | (u8::from(r.mcu_wpu().bit_is_set()) << 4)
        | (u8::from(r.mcu_wpd().bit_is_set()) << 5)
        | (u8::from(r.mcu_ie().bit_is_set()) << 6)
}

#[cfg(feature = "leak-schedule")]
fn apply_and_readback_leak_pulls(arm: od_device::power::LeakageArm) -> (u8, u8) {
    // Only adjust weak pull-up/pull-down on GPIO7 (MISO) and GPIO6 (BUSY);
    // never change direction or disable input-enable.
    let io_mux = esp_hal::peripherals::IO_MUX::regs();
    io_mux
        .gpio(7)
        .modify(|_, w| w.fun_wpu().bit(arm.miso_pull_up()).fun_wpd().clear_bit());
    io_mux
        .gpio(6)
        .modify(|_, w| w.fun_wpu().clear_bit().fun_wpd().bit(arm.busy_pull_down()));
    (pack_io_mux_pad_bits(7), pack_io_mux_pad_bits(6))
}
