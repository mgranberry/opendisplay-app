#![forbid(unsafe_code)]

//! `JobSpec::WriteConfig`: stop-and-wait `CMD_CONFIG_WRITE` / `CMD_CONFIG_CHUNK` frames.

use od_host::coordinator::identity::{DiscoveryObservation, DiscoveryPayload, HardwareKey};
use od_host::coordinator::ports::{FakeAuthenticator, MemoryStorage};
use od_host::coordinator::types::{
    CallerId, CallerPermissions, ConnectionHandle, CoordinatorConfig, JobSpec, RejectReason,
    ResultLookup, RouteCapabilities, RouteKind, RouteSelection, StepResult, TerminalOutcome,
    WriteMode,
};
use od_host::coordinator::{Coordinator, CoordinatorEffect, CoordinatorEvent};
use od_proto::config::ConfigWriter;
use od_proto::generated::wire_constants as wire;

/// Real EN04 7.5" config read over BLE (1836 bytes: ten chunks).
const EN04_CONFIG: &[u8] = include_bytes!("../src/bin/od/testdata/en04_7in5_config.bin");
const CHUNK_SIZE: usize = wire::CONFIG_CHUNK_SIZE as usize;
/// Two-byte command header.
const HEADER_LEN: usize = wire::BLE_CMD_HEADER_SIZE as usize;
/// `CMD_CONFIG_WRITE` carries the total length ahead of the first chunk of a multi-chunk config.
const LENGTH_PREFIX_LEN: usize = 2;

fn bare_ack(opcode_low: u8) -> Vec<u8> {
    vec![wire::RESP_ACK as u8, opcode_low]
}

fn transmit_of(
    effects: &[CoordinatorEffect],
) -> Option<(od_host::coordinator::types::WriteId, Vec<u8>)> {
    effects.iter().find_map(|e| match e {
        CoordinatorEffect::Transmit {
            write_id, frame, ..
        } => Some((*write_id, frame.clone())),
        _ => None,
    })
}

struct Harness {
    coord: Coordinator<MemoryStorage>,
    auth: FakeAuthenticator,
    dev: od_host::coordinator::types::DeviceId,
    handle: ConnectionHandle,
    generation: od_host::coordinator::types::ConnectionGeneration,
    now: u64,
    effects: Vec<CoordinatorEffect>,
}

impl Harness {
    fn start(config: Vec<u8>) -> (Self, CallerId, od_host::coordinator::types::JobId) {
        let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
        let mut auth = FakeAuthenticator::always_succeed(None);
        let dev = coord
            .ingest_discovery(DiscoveryObservation {
                route_kind: RouteKind::Ble {
                    address: Some([0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x01]),
                    peripheral_id: "cfg-write".into(),
                },
                route_caps: RouteCapabilities {
                    max_payload: 244,
                    write_mode: WriteMode::WithResponse,
                    supports_ordered_drain: true,
                    supports_encryption: false,
                    browser_caps: None,
                },
                display_name: None,
                hardware_key: Some(HardwareKey::Serial("CFG-W".into())),
                target_hint: None,
                panel_hint: None,
                payload: DiscoveryPayload::None,
            })
            .unwrap();
        let caller = CallerId::new("config-test");
        let job = coord
            .submit_job(
                0,
                caller.clone(),
                CallerPermissions::default(),
                dev,
                RouteSelection::Automatic,
                JobSpec::WriteConfig(config),
            )
            .unwrap();
        let effects = coord.step_turn(0, None, &mut auth).effects.into_vec();
        let (route_id, generation) = effects
            .iter()
            .find_map(|e| match *e {
                CoordinatorEffect::Connect {
                    route_id,
                    generation,
                    ..
                } => Some((route_id, generation)),
                _ => None,
            })
            .expect("connect effect");
        let handle = ConnectionHandle(7);
        let effects = coord
            .step_turn(
                1,
                Some(CoordinatorEvent::Connected {
                    device_id: dev,
                    route_id,
                    handle,
                    generation,
                }),
                &mut auth,
            )
            .effects
            .into_vec();
        (
            Self {
                coord,
                auth,
                dev,
                handle,
                generation,
                now: 2,
                effects,
            },
            caller,
            job,
        )
    }

    /// Complete the in-flight write, ACK it, and return the next transmitted frame.
    fn ack_current_frame(&mut self) -> Option<Vec<u8>> {
        let (write_id, frame) = transmit_of(&self.effects).expect("a frame to transmit");
        let _ = self
            .coord
            .step_turn(
                self.now,
                Some(CoordinatorEvent::WriteCompleted {
                    device_id: self.dev,
                    handle: self.handle,
                    generation: self.generation,
                    write_id,
                }),
                &mut self.auth,
            )
            .effects
            .into_vec();
        self.now += 1;
        self.effects = self
            .coord
            .step_turn(
                self.now,
                Some(CoordinatorEvent::Notification {
                    device_id: self.dev,
                    handle: self.handle,
                    generation: self.generation,
                    frame: bare_ack(frame[1]),
                }),
                &mut self.auth,
            )
            .effects
            .into_vec();
        self.now += 1;
        // The ACK of the final frame ends the job; otherwise the next frame follows (possibly on
        // the next poll).
        if transmit_of(&self.effects).is_none() {
            self.effects = self
                .coord
                .step_turn(self.now, None, &mut self.auth)
                .effects
                .into_vec();
        }
        Some(frame)
    }
}

#[test]
fn multi_chunk_config_is_sent_stop_and_wait_and_completes() {
    let (mut h, caller, job) = Harness::start(EN04_CONFIG.to_vec());
    let mut sent = Vec::new();
    while transmit_of(&h.effects).is_some() {
        sent.push(h.ack_current_frame().unwrap());
    }

    let expected_frames = EN04_CONFIG.len().div_ceil(CHUNK_SIZE);
    assert_eq!(sent.len(), expected_frames);
    // First frame: CMD_CONFIG_WRITE, total length prefix, then one chunk; the rest are CMD_CONFIG_CHUNK.
    assert_eq!(sent[0][..HEADER_LEN], [0, wire::CMD_CONFIG_WRITE as u8]);
    assert_eq!(
        u16::from_le_bytes([sent[0][HEADER_LEN], sent[0][HEADER_LEN + 1]]) as usize,
        EN04_CONFIG.len()
    );
    for frame in &sent[1..] {
        assert_eq!(frame[..HEADER_LEN], [0, wire::CMD_CONFIG_CHUNK as u8]);
    }
    let mut reassembled = sent[0][HEADER_LEN + LENGTH_PREFIX_LEN..].to_vec();
    for frame in &sent[1..] {
        reassembled.extend_from_slice(&frame[HEADER_LEN..]);
    }
    assert_eq!(reassembled, EN04_CONFIG);

    match h.coord.lookup_result(h.now, &caller, job) {
        ResultLookup::Completed(TerminalOutcome::Completed(result)) => assert_eq!(
            result.steps,
            vec![StepResult::ConfigWritten {
                bytes: EN04_CONFIG.len()
            }]
        ),
        other => panic!("expected completed config write, got {other:?}"),
    }
}

#[test]
fn single_frame_config_has_no_length_prefix() {
    // Smallest valid config: header, version, no packets, CRC.
    let mut config = vec![0, 0, od_proto::config::CONFIG_FORMAT_VERSION];
    let crc = od_proto::config::config_crc(&config).unwrap();
    config.extend_from_slice(&crc.to_le_bytes());
    ConfigWriter::new(&config).unwrap();
    let (mut h, caller, job) = Harness::start(config.clone());
    let frame = h.ack_current_frame().unwrap();
    assert_eq!(frame[..HEADER_LEN], [0, wire::CMD_CONFIG_WRITE as u8]);
    assert_eq!(&frame[HEADER_LEN..], config.as_slice());
    assert!(matches!(
        h.coord.lookup_result(h.now, &caller, job),
        ResultLookup::Completed(TerminalOutcome::Completed(_))
    ));
}

#[test]
fn nack_fails_the_job_as_uncertain_only_after_final_frame() {
    let (mut h, caller, job) = Harness::start(EN04_CONFIG.to_vec());
    let (write_id, frame) = transmit_of(&h.effects).unwrap();
    let _ = h
        .coord
        .step_turn(
            h.now,
            Some(CoordinatorEvent::WriteCompleted {
                device_id: h.dev,
                handle: h.handle,
                generation: h.generation,
                write_id,
            }),
            &mut h.auth,
        )
        .effects
        .into_vec();
    let effects = h
        .coord
        .step_turn(
            h.now + 1,
            Some(CoordinatorEvent::Notification {
                device_id: h.dev,
                handle: h.handle,
                generation: h.generation,
                frame: vec![wire::RESP_NACK as u8, frame[1], 0x00],
            }),
            &mut h.auth,
        )
        .effects
        .into_vec();
    // The failed link drains and disconnects before the job result is published.
    let drain_token = effects
        .iter()
        .find_map(|e| match e {
            CoordinatorEffect::BeginOrderedDrain { drain_token, .. } => Some(*drain_token),
            _ => None,
        })
        .expect("ordered drain after failure");
    let effects = h
        .coord
        .step_turn(
            h.now + 2,
            Some(CoordinatorEvent::OrderedDrainCompleted {
                device_id: h.dev,
                handle: h.handle,
                generation: h.generation,
                drain_token,
            }),
            &mut h.auth,
        )
        .effects
        .into_vec();
    if effects
        .iter()
        .any(|e| matches!(e, CoordinatorEffect::Disconnect { .. }))
    {
        let _ = h
            .coord
            .step_turn(
                h.now + 3,
                Some(CoordinatorEvent::Disconnected {
                    device_id: h.dev,
                    handle: h.handle,
                    generation: h.generation,
                }),
                &mut h.auth,
            )
            .effects
            .into_vec();
    }
    match h.coord.lookup_result(h.now + 4, &caller, job) {
        ResultLookup::Completed(TerminalOutcome::Failed {
            outcome_uncertain, ..
        }) => assert!(
            !outcome_uncertain,
            "first-frame rejection cannot have changed the device"
        ),
        other => panic!("expected failed job, got {other:?}"),
    }
}

#[test]
fn invalid_config_is_rejected_at_submission() {
    let mut coord = Coordinator::new(CoordinatorConfig::default(), MemoryStorage::default());
    let dev = coord
        .ingest_discovery(DiscoveryObservation {
            route_kind: RouteKind::Ble {
                address: None,
                peripheral_id: "bad".into(),
            },
            route_caps: RouteCapabilities::default(),
            display_name: None,
            hardware_key: Some(HardwareKey::Serial("BAD".into())),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        })
        .unwrap();
    let mut corrupt = EN04_CONFIG.to_vec();
    let last = corrupt.len() - 1;
    corrupt[last] ^= 0xff;
    assert_eq!(
        coord.submit_job(
            0,
            CallerId::new("t"),
            CallerPermissions::default(),
            dev,
            RouteSelection::Automatic,
            JobSpec::WriteConfig(corrupt),
        ),
        Err(RejectReason::InvalidSpec)
    );
}
