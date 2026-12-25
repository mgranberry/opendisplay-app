//! Integration tests for `serve_tcp_connection_with_energy` (`od-device-net`):
//! 1. Drops high-energy radio state after `RadioCadence`'s grace deadline while
//!    still connected, without losing frame alignment on subsequent frames.
//! 2. Closes hung idle connections cleanly at `idle_timeout_ms` and releases
//!    high-energy radio state.
//! 3. Drops high-energy radio state *before* `DisplaySink::refresh()` begins
//!    and never strands high-energy state on disconnect.

use core::cell::Cell;
use core::convert::Infallible;
use core::future::poll_fn;
use core::task::Poll;
use std::rc::Rc;

use embedded_io_async::{ErrorType, Read, Write};
use od_device::control::{ControlCommitError, DeviceControl, DeviceIdentConfig};
use od_device::ota::NoopOtaSink;
use od_device::{DisplayConfiguration, DisplaySink, PartialRect, RefreshMode, SharedDevice};
use od_device_net::cadence::{
    RadioCadence, RadioCadenceConfig, RadioCadenceState, RadioEnergyController,
};
use od_device_net::framing::{encode_framed, LAN_HEADER_LEN};
use od_device_net::session::{serve_tcp_connection_with_energy, DEFAULT_TCP_IDLE_TIMEOUT_MS};
use od_proto::generated::wire_constants as wire;
use od_proto::identity::FirmwareTarget;

struct TestControl {
    display: DisplayConfiguration,
}

impl od_device::control::BoardCrypto for TestControl {
    fn aes_engine(&self) -> &dyn od_device::control::BlockCipher128 {
        &od_crypto_rust::SoftwareAes128
    }
    fn p256_engine(&self) -> &dyn od_device::control::P256Provider {
        &od_crypto_rust::sec2::ecdh::SoftwareP256
    }
}

impl DeviceControl for TestControl {
    type Crypto = Self;

    fn board_crypto(&self) -> &Self::Crypto {
        self
    }

    fn board_crypto_mut(&mut self) -> &mut Self::Crypto {
        self
    }

    fn ident(&self) -> DeviceIdentConfig {
        DeviceIdentConfig {
            display: self.display,
            target: FirmwareTarget::Nrf52840,
            panel_ic_type: 0x0013,
            board: Some("test"),
        }
    }

    fn current_config(&self) -> &[u8] {
        &[]
    }

    async fn commit_config(&mut self, _blob: &[u8]) -> Result<(), ControlCommitError> {
        Ok(())
    }

    fn reboot(&mut self) -> ! {
        unreachable!("reboot not expected")
    }
}

struct RecordingEnergy {
    active: Rc<Cell<bool>>,
    transitions: Vec<bool>,
}

impl RecordingEnergy {
    fn new(active: Rc<Cell<bool>>) -> Self {
        Self {
            active,
            transitions: Vec::new(),
        }
    }
}

impl RadioEnergyController for RecordingEnergy {
    fn set_high_energy(&mut self, active: bool) {
        if self.active.get() != active || self.transitions.is_empty() {
            self.active.set(active);
            self.transitions.push(active);
        }
    }
}

struct RefreshObservingSink {
    energy_active: Rc<Cell<bool>>,
    energy_during_refresh: Option<bool>,
    refresh_count: usize,
}

impl DisplaySink for RefreshObservingSink {
    type Error = Infallible;

    async fn begin_frame(
        &mut self,
        _display: DisplayConfiguration,
        _partial_rect: Option<PartialRect>,
    ) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn write_chunk(&mut self, _offset: usize, _packed: &[u8]) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn refresh(&mut self, _mode: RefreshMode) -> Result<(), Self::Error> {
        self.energy_during_refresh = Some(self.energy_active.get());
        self.refresh_count += 1;
        Ok(())
    }

    async fn abort(&mut self) {}
}

/// Scripted TCP stream where each chunk becomes readable only once `clock_ms >= release_at_ms`.
/// When all chunks are consumed and `eof_at_ms` is `None`, reads stay pending forever (simulating
/// a half-open / hung TCP peer).
struct TimedStream {
    clock_ms: Rc<Cell<u64>>,
    chunks: Vec<(u64, Vec<u8>)>,
    chunk_idx: usize,
    chunk_pos: usize,
    eof_at_ms: Option<u64>,
    tx: Vec<u8>,
}

impl ErrorType for TimedStream {
    type Error = Infallible;
}

impl Read for TimedStream {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        poll_fn(|_cx| {
            let now = self.clock_ms.get();
            if self.chunk_idx < self.chunks.len() {
                let (release_ms, ref data) = self.chunks[self.chunk_idx];
                if now < release_ms {
                    return Poll::Pending;
                }
                let rem = data.len() - self.chunk_pos;
                let n = rem.min(buf.len());
                buf[..n].copy_from_slice(&data[self.chunk_pos..self.chunk_pos + n]);
                self.chunk_pos += n;
                if self.chunk_pos == data.len() {
                    self.chunk_idx += 1;
                    self.chunk_pos = 0;
                }
                return Poll::Ready(Ok(n));
            }
            if let Some(eof_ms) = self.eof_at_ms {
                if now >= eof_ms {
                    return Poll::Ready(Ok(0));
                }
            }
            Poll::Pending
        })
        .await
    }
}

impl Write for TimedStream {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        self.tx.extend_from_slice(buf);
        Ok(buf.len())
    }

    async fn flush(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

fn frame_bytes(payload: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; payload.len() + LAN_HEADER_LEN];
    let n = encode_framed(payload, &mut out).expect("encode_framed");
    out.truncate(n);
    out
}

fn read_ident_frame() -> Vec<u8> {
    frame_bytes(&(wire::CMD_READ_IDENT as u16).to_be_bytes())
}

#[test]
fn grace_period_drops_high_energy_while_connected_without_losing_alignment() {
    let clock = Rc::new(Cell::new(0u64));
    let active = Rc::new(Cell::new(false));

    // Frame 1 at t=0, pause past 2000ms grace, Frame 2 at t=3000ms, clean EOF at t=3500ms.
    let mut stream = TimedStream {
        clock_ms: clock.clone(),
        chunks: vec![(0, read_ident_frame()), (3_000, read_ident_frame())],
        chunk_idx: 0,
        chunk_pos: 0,
        eof_at_ms: Some(3_500),
        tx: Vec::new(),
    };

    let display = DisplayConfiguration {
        width: 16,
        height: 16,
        color_scheme: 0,
        supports_partial: false,
    };
    let mut device = SharedDevice::<1024>::new(display).expect("device");
    let mut control = TestControl { display };
    let mut sink = RefreshObservingSink {
        energy_active: active.clone(),
        energy_during_refresh: None,
        refresh_count: 0,
    };
    let mut ota = NoopOtaSink;
    let mut cadence = RadioCadence::new(RadioCadenceConfig {
        idle_poll_ms: 6_000,
        active_poll_ms: 15,
        grace_ms: 2_000,
    });
    let mut energy = RecordingEnergy::new(active.clone());
    let mut rx_buf = [0u8; 4096];
    let mut chunk_buf = [0u8; 640];
    let mut config_scratch = [0u8; 512];

    let clock_for_now = clock.clone();
    let clock_for_sleep = clock.clone();
    let res = futures::executor::block_on(serve_tcp_connection_with_energy(
        &mut stream,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota,
        &mut cadence,
        &mut energy,
        Some(DEFAULT_TCP_IDLE_TIMEOUT_MS),
        &mut rx_buf,
        &mut chunk_buf,
        &mut config_scratch,
        || clock_for_now.get(),
        async |deadline_ms| {
            // Advance deterministic fake clock to the requested deadline (or next event).
            let cur = clock_for_sleep.get();
            let target = if cur < 2_000 && deadline_ms >= 2_000 {
                2_000
            } else if cur < 3_000 && deadline_ms >= 3_000 {
                3_000
            } else if cur < 3_500 && deadline_ms >= 3_500 {
                3_500
            } else {
                deadline_ms
            };
            clock_for_sleep.set(target);
        },
    ));

    assert!(res.is_ok());
    assert_eq!(cadence.state(), RadioCadenceState::Idle);
    assert!(!active.get());
    // Must have: entered HE (true), relaxed at grace (false), re-entered HE for frame 2 (true),
    // and relaxed on EOF (false).
    assert_eq!(energy.transitions, vec![true, false, true, false]);
    // Both READ_IDENT replies must have been written cleanly.
    let mut pos = 0usize;
    let mut reply_count = 0usize;
    while pos + LAN_HEADER_LEN <= stream.tx.len() {
        let len = usize::from(u16::from_le_bytes([stream.tx[pos], stream.tx[pos + 1]]));
        pos += LAN_HEADER_LEN + len;
        reply_count += 1;
    }
    assert_eq!(reply_count, 2);
    assert_eq!(pos, stream.tx.len());
}

#[test]
fn idle_timeout_closes_hung_connection_and_releases_high_energy() {
    let clock = Rc::new(Cell::new(0u64));
    let active = Rc::new(Cell::new(false));

    // Frame 1 at t=0, then peer hangs forever (eof_at_ms = None).
    let mut stream = TimedStream {
        clock_ms: clock.clone(),
        chunks: vec![(0, read_ident_frame())],
        chunk_idx: 0,
        chunk_pos: 0,
        eof_at_ms: None,
        tx: Vec::new(),
    };

    let display = DisplayConfiguration {
        width: 16,
        height: 16,
        color_scheme: 0,
        supports_partial: false,
    };
    let mut device = SharedDevice::<1024>::new(display).expect("device");
    let mut control = TestControl { display };
    let mut sink = RefreshObservingSink {
        energy_active: active.clone(),
        energy_during_refresh: None,
        refresh_count: 0,
    };
    let mut ota = NoopOtaSink;
    let mut cadence = RadioCadence::new(RadioCadenceConfig {
        idle_poll_ms: 6_000,
        active_poll_ms: 15,
        grace_ms: 2_000,
    });
    let mut energy = RecordingEnergy::new(active.clone());
    let mut rx_buf = [0u8; 4096];
    let mut chunk_buf = [0u8; 640];
    let mut config_scratch = [0u8; 512];

    let clock_for_now = clock.clone();
    let clock_for_sleep = clock.clone();
    let res = futures::executor::block_on(serve_tcp_connection_with_energy(
        &mut stream,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota,
        &mut cadence,
        &mut energy,
        Some(DEFAULT_TCP_IDLE_TIMEOUT_MS),
        &mut rx_buf,
        &mut chunk_buf,
        &mut config_scratch,
        || clock_for_now.get(),
        async |deadline_ms| {
            clock_for_sleep.set(deadline_ms);
        },
    ));

    assert!(res.is_ok());
    assert_eq!(clock.get(), DEFAULT_TCP_IDLE_TIMEOUT_MS);
    assert_eq!(cadence.state(), RadioCadenceState::Idle);
    assert!(!active.get());
    assert_eq!(energy.transitions, vec![true, false]);
}

#[test]
fn refresh_drops_high_energy_before_sink_refresh_runs() {
    let clock = Rc::new(Cell::new(0u64));
    let active = Rc::new(Cell::new(false));

    // Direct write 16x16 1bpp (32 B): CMD_DIRECT_WRITE_START (0x0070), DATA (0x0071), END (0x0072).
    let start_cmd = (wire::CMD_DIRECT_WRITE_START as u16).to_be_bytes();
    let mut data_cmd = Vec::with_capacity(2 + 32);
    data_cmd.extend_from_slice(&(wire::CMD_DIRECT_WRITE_DATA as u16).to_be_bytes());
    data_cmd.extend_from_slice(&[0xAAu8; 32]);
    let mut end_cmd = Vec::with_capacity(3);
    end_cmd.extend_from_slice(&(wire::CMD_DIRECT_WRITE_END as u16).to_be_bytes());
    end_cmd.push(0x00); // full refresh

    let mut wire_bytes = Vec::new();
    wire_bytes.extend_from_slice(&frame_bytes(&start_cmd));
    wire_bytes.extend_from_slice(&frame_bytes(&data_cmd));
    wire_bytes.extend_from_slice(&frame_bytes(&end_cmd));

    let mut stream = TimedStream {
        clock_ms: clock.clone(),
        chunks: vec![(0, wire_bytes)],
        chunk_idx: 0,
        chunk_pos: 0,
        eof_at_ms: Some(0),
        tx: Vec::new(),
    };

    let display = DisplayConfiguration {
        width: 16,
        height: 16,
        color_scheme: 0,
        supports_partial: false,
    };
    let mut device = SharedDevice::<1024>::new(display).expect("device");
    let mut control = TestControl { display };
    let mut sink = RefreshObservingSink {
        energy_active: active.clone(),
        energy_during_refresh: None,
        refresh_count: 0,
    };
    let mut ota = NoopOtaSink;
    let mut cadence = RadioCadence::new(RadioCadenceConfig {
        idle_poll_ms: 6_000,
        active_poll_ms: 15,
        grace_ms: 2_000,
    });
    let mut energy = RecordingEnergy::new(active.clone());
    let mut rx_buf = [0u8; 4096];
    let mut chunk_buf = [0u8; 640];
    let mut config_scratch = [0u8; 512];

    let clock_for_now = clock.clone();
    let res = futures::executor::block_on(serve_tcp_connection_with_energy(
        &mut stream,
        &mut device,
        &mut sink,
        &mut control,
        &mut ota,
        &mut cadence,
        &mut energy,
        Some(DEFAULT_TCP_IDLE_TIMEOUT_MS),
        &mut rx_buf,
        &mut chunk_buf,
        &mut config_scratch,
        || clock_for_now.get(),
        async |_deadline_ms| core::future::pending::<()>().await,
    ));

    assert!(res.is_ok());
    assert_eq!(sink.refresh_count, 1);
    assert_eq!(
        sink.energy_during_refresh,
        Some(false),
        "high-energy radio state must be dropped before DisplaySink::refresh() runs"
    );
    assert!(!active.get());
}
