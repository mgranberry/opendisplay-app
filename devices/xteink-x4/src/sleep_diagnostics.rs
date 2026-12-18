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

pub struct Reporter {
    boot: Instant,
    last_report: Instant,
    last_light_sleep_us: u32,
    light_sleep_us: u64,
}

impl Reporter {
    pub fn new() -> Self {
        let now = Instant::now();
        Self {
            boot: now,
            last_report: now,
            last_light_sleep_us: od_light_sleep_elapsed_us(),
            light_sleep_us: 0,
        }
    }

    pub fn update(&mut self) {
        let now = Instant::now();
        let current_light_sleep_us = od_light_sleep_elapsed_us();
        self.light_sleep_us +=
            u64::from(current_light_sleep_us.wrapping_sub(self.last_light_sleep_us));
        self.last_light_sleep_us = current_light_sleep_us;

        if now.saturating_duration_since(self.last_report) < REPORT_INTERVAL {
            return;
        }
        self.last_report = now;

        let observed = now.saturating_duration_since(self.boot).as_secs();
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
