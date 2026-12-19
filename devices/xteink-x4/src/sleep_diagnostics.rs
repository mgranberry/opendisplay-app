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
    probe_us: [u32; 3],
    peak_cpu_mhz: u8,
    probe_frame: [u8; 10],
    counters: [u32; 8],
    wake: [u8; 10],
    fast: u16,
    detail: [u8; 10],
    boot: Instant,
    last_report: Instant,
    last_light_sleep_us: u32,
    light_sleep_us: u64,
}

impl Reporter {
    pub fn new() -> Self {
        let now = Instant::now();
        Self {
            probe_us: [0; 3],
            peak_cpu_mhz: 0,
            probe_frame: [0; 10],
            counters: [0; 8],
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
        self.fast += fast as u16;
        let cpu_mhz = esp_hal::clock::cpu_clock().as_mhz() as u8;
        self.peak_cpu_mhz = self.peak_cpu_mhz.max(cpu_mhz);
        let now = Instant::now();
        let current_light_sleep_us = od_light_sleep_elapsed_us();
        self.light_sleep_us +=
            u64::from(current_light_sleep_us.wrapping_sub(self.last_light_sleep_us));
        self.last_light_sleep_us = current_light_sleep_us;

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
        if now.saturating_duration_since(self.last_report) < REPORT_INTERVAL {
            return;
        }
        self.last_report = now;

        let observed = now.saturating_duration_since(self.boot).as_secs();
        self.probe_frame = [b'P', (observed / 60) as u8, 0, 0, 0, 0, 0, 0, 0, 0];
        for (field, total) in self.probe_frame[2..8]
            .chunks_exact_mut(2)
            .zip(self.probe_us)
        {
            let tenths_ms = (total / 100).min(u16::MAX as u32) as u16;
            field.copy_from_slice(&tenths_ms.to_le_bytes());
        }
        self.probe_frame[8] = cpu_mhz;
        self.probe_frame[9] = self.peak_cpu_mhz;
        self.peak_cpu_mhz = 0;
        self.probe_us = [0; 3];
        let counts = esp_hal::rtc_cntl::sleep::od_counts();
        let [entries, refused, rejected, ble, timer, bt, gpio, other]: [u32; 8] =
            core::array::from_fn(|i| counts[i].wrapping_sub(self.counters[i]));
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
            .chunks_exact_mut(2)
            .zip([timer, bt, gpio, other])
        {
            dst.copy_from_slice(&((n / 1000).min(u16::MAX as u32) as u16).to_le_bytes());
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
