//! End-to-end integration test for `od-host`'s `Sec2AsyncTransport` against a
//! real `od_device_net::serve_tcp_connection` locked device (`OD-29`).

use std::net::TcpListener;
use std::pin::pin;
use std::task::{Context, Poll, Waker};
use std::thread;

use embedded_io_async::{ErrorKind, ErrorType, Read, Write};
use od_device::control::{ControlCommitError, DeviceControl, DeviceIdentConfig};
use od_device::ota::NoopOtaSink;
use od_device::security::build_claimed_security_config;
use od_device::{DisplayConfiguration, DisplaySink, PartialRect, RefreshMode, SharedDevice};
use od_device_net::cadence::{RadioCadence, RadioCadenceConfig};
use od_device_net::session::serve_tcp_connection;
use od_host::coordinator::identity::{DiscoveryObservation, DiscoveryPayload, HardwareKey};
use od_host::coordinator::ports::{FakeAuthenticator, MemoryStorage};
use od_host::coordinator::types::{
    CallerId, CallerPermissions, CoordinatorConfig, CoordinatorEffect, DeviceId, JobSpec,
    ResultLookup, RouteCapabilities, RouteKind, RouteSelection, StepResult, TerminalOutcome,
};
use od_host::coordinator::Coordinator;
use od_host::lan::{SystemAsyncClock, TcpTransport, LAN_MAX_PAYLOAD};
use od_host::sec2_client::{parse_encryption_key_hex, Sec2AsyncTransport, SEC2_H2D_OVERHEAD};
use od_host::update::{AsyncClock, AsyncTransport};
use od_proto::config::FlexBuilder;
use od_proto::identity::FirmwareTarget;

struct StdTcpStream(std::net::TcpStream);

impl ErrorType for StdTcpStream {
    type Error = ErrorKind;
}

impl Read for StdTcpStream {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        std::io::Read::read(&mut self.0, buf).map_err(|_| ErrorKind::Other)
    }
}

impl Write for StdTcpStream {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        std::io::Write::write(&mut self.0, buf).map_err(|_| ErrorKind::Other)
    }

    async fn flush(&mut self) -> Result<(), Self::Error> {
        std::io::Write::flush(&mut self.0).map_err(|_| ErrorKind::Other)
    }
}

struct NoopSink;

impl DisplaySink for NoopSink {
    type Error = ();

    async fn begin_frame(
        &mut self,
        _config: DisplayConfiguration,
        _region: Option<PartialRect>,
    ) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn write_chunk(&mut self, _offset: usize, _packed: &[u8]) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn refresh(&mut self, _mode: RefreshMode) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn abort(&mut self) {}
}

struct TestControl {
    display: DisplayConfiguration,
    config: Vec<u8>,
    uid: [u8; 8],
    rng_state: u64,
}

impl od_device::control::BoardCrypto for TestControl {
    fn fill_auth_random(&mut self, dest: &mut [u8]) -> bool {
        for b in dest.iter_mut() {
            self.rng_state = self
                .rng_state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            *b = (self.rng_state >> 32) as u8;
        }
        true
    }

    fn aes_engine(&self) -> &dyn od_device::control::BlockCipher128 {
        &od_crypto_rust::SoftwareAes128
    }

    fn p256_engine(&self) -> &dyn od_device::control::P256Provider {
        &od_crypto_rust::sec2::ecdh::SoftwareP256
    }

    fn sec2_uid(&self) -> [u8; 8] {
        self.uid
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
            target: FirmwareTarget::Esp32,
            panel_ic_type: 39,
            board: Some("test-x4"),
        }
    }

    fn current_config(&self) -> &[u8] {
        &self.config
    }

    async fn commit_config(&mut self, blob: &[u8]) -> Result<(), ControlCommitError> {
        self.config = blob.to_vec();
        Ok(())
    }

    fn reboot(&mut self) -> ! {
        unreachable!("reboot not expected in test")
    }
}

fn block_on_single<F: std::future::Future>(fut: F) -> F::Output {
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    let mut fut = pin!(fut);
    loop {
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(val) => return val,
            Poll::Pending => thread::sleep(std::time::Duration::from_millis(1)),
        }
    }
}

fn spawn_device_server(config: Vec<u8>, uid: [u8; 8]) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr").to_string();
    let handle = thread::spawn(move || {
        let Ok((stream, _)) = listener.accept() else {
            return;
        };
        let display = DisplayConfiguration {
            width: 32,
            height: 16,
            color_scheme: 0,
            supports_partial: true,
        };
        let mut device: SharedDevice<4096> = SharedDevice::new(display).unwrap();
        let mut sink = NoopSink;
        let mut control = TestControl {
            display,
            config,
            uid,
            rng_state: 0x1234_5678_9abc_def0,
        };
        let mut ota_sink = NoopOtaSink;
        let mut cadence = RadioCadence::new(RadioCadenceConfig::default());
        let mut rx_buf = [0u8; 512];
        let mut chunk_buf = [0u8; 512];
        let mut scratch = [0u8; 1024];
        let mut tcp = StdTcpStream(stream);
        let mut t_ms = 1_000u64;
        let _ = block_on_single(serve_tcp_connection(
            &mut tcp,
            &mut device,
            &mut sink,
            &mut control,
            &mut ota_sink,
            &mut cadence,
            &mut rx_buf,
            &mut chunk_buf,
            &mut scratch,
            || {
                t_ms += 1;
                t_ms
            },
        ));
    });
    (addr, handle)
}

fn run_read_config(addr: &str, key: Option<[u8; 16]>) -> Result<Vec<u8>, String> {
    let (host, port_s) = addr.rsplit_once(':').unwrap();
    let port: u16 = port_s.parse().unwrap();
    let mut coord = Coordinator::new(
        CoordinatorConfig {
            connect_timeout_ms: 5_000,
            write_timeout_ms: 5_000,
            ..CoordinatorConfig::default()
        },
        MemoryStorage::default(),
    );
    let max_payload = if key.is_some() {
        LAN_MAX_PAYLOAD - SEC2_H2D_OVERHEAD
    } else {
        LAN_MAX_PAYLOAD
    };
    let dev: DeviceId = coord
        .ingest_discovery_at(
            0,
            DiscoveryObservation {
                route_kind: RouteKind::Lan {
                    host: host.to_string(),
                    port,
                },
                route_caps: RouteCapabilities {
                    max_payload,
                    supports_encryption: key.is_some(),
                    ..RouteCapabilities::default()
                },
                display_name: Some(addr.to_string()),
                hardware_key: Some(HardwareKey::Serial(addr.to_string())),
                target_hint: None,
                panel_hint: None,
                payload: DiscoveryPayload::None,
            },
        )
        .unwrap();
    let clock = SystemAsyncClock::new();
    let raw = TcpTransport::new(addr.to_string(), clock.clone());
    let mut transport = Sec2AsyncTransport::new(raw, key, LAN_MAX_PAYLOAD);

    block_on_single(async move {
        let mut auth = FakeAuthenticator::always_succeed(None);
        let caller = CallerId::new("test");
        let job_id = coord
            .submit_job(
                clock.now_ms(),
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::ReadConfig,
            )
            .map_err(|e| format!("submit: {e:?}"))?;

        loop {
            let now = clock.now_ms();
            let effects: Vec<CoordinatorEffect> =
                coord.step_turn(now, None, &mut auth).effects.into_vec();
            if !effects.is_empty() {
                transport.dispatch(effects, now).await;
            }
            if let ResultLookup::Completed(outcome) = coord.lookup_result(now, &caller, job_id) {
                return match outcome {
                    TerminalOutcome::Completed(res) => res
                        .steps
                        .into_iter()
                        .find_map(|s| match s {
                            StepResult::ConfigRead { raw_config, .. } => Some(raw_config),
                            _ => None,
                        })
                        .ok_or_else(|| "missing ConfigRead step".into()),
                    other => Err(format!("job failed: {other:?}")),
                };
            }
            let ev = transport
                .next_event()
                .await
                .ok_or_else(|| "transport closed".to_string())?;
            let ev_ms = clock.now_ms();
            let more = coord
                .step_turn(ev_ms, Some(ev), &mut auth)
                .effects
                .into_vec();
            if !more.is_empty() {
                transport.dispatch(more, ev_ms).await;
            }
        }
    })
}

#[test]
fn parse_encryption_key_hex_validates_format() {
    let key = parse_encryption_key_hex("0x1023456789abcdeffedcba9876543210").unwrap();
    assert_eq!(
        key,
        [
            0x10, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0xfe, 0xdc, 0xba, 0x98, 0x76, 0x54,
            0x32, 0x10
        ]
    );
    assert!(parse_encryption_key_hex("1023").is_err());
    assert!(parse_encryption_key_hex("zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz").is_err());
}

#[test]
fn sec2_async_transport_authenticates_reads_locked_config_and_rejects_wrong_key() {
    let key = [0xA5u8; 16];
    let wrong_key = [0x5Au8; 16];
    let uid = [0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08];

    // Build a >200 B config blob so CMD_CONFIG_READ spans multiple sealed chunks.
    let mut base_buf = [0u8; 256];
    let mut builder = FlexBuilder::new(&mut base_buf).unwrap();
    let pad = [0x3Cu8; 180];
    builder.push_raw(0xF0, &pad).unwrap();
    let base_bytes = builder.finish().unwrap().to_vec();

    let mut locked_buf = [0u8; 384];
    let locked_blob = build_claimed_security_config(&key, 60, &base_bytes, &mut locked_buf)
        .unwrap()
        .to_vec();

    // 1. Valid key authenticates over SEC2 and reads the exact locked config.
    let (addr, server) = spawn_device_server(locked_blob.clone(), uid);
    let read_back = run_read_config(&addr, Some(key)).expect("SEC2 config read succeeds");
    assert_eq!(read_back, locked_blob);
    let _ = server.join();

    // 2. Wrong key fails closed during SEC2 handshake.
    let (addr2, server2) = spawn_device_server(locked_blob, uid);
    let err = run_read_config(&addr2, Some(wrong_key)).expect_err("wrong key must fail");
    assert!(
        err.contains("Failed") || err.contains("SEC2") || err.contains("Auth"),
        "unexpected error: {err}"
    );
    let _ = server2.join();

    // 3. Unlocked device with key provided passes through cleanly as plaintext.
    let (addr3, server3) = spawn_device_server(base_bytes.clone(), uid);
    let open_back = run_read_config(&addr3, Some(key)).expect("open device config read succeeds");
    assert_eq!(open_back, base_bytes);
    let _ = server3.join();
}
