//! Reusable deterministic trace recorder for `od_host::coordinator::Coordinator`
//! (`OD-164`).
//!
//! Records ordered inputs, typed IDs, emitted effects (without key material or
//! image bytes), next deadline, and terminal outcomes so migrations under
//! `OD-166`..`OD-170` can assert exact behavioral parity.

#![allow(dead_code)]

use od_host::coordinator::identity::{DiscoveryObservation, DiscoveryPayload, HardwareKey};
use od_host::coordinator::ports::{Clock, FakeAuthenticator, FakeClock, MemoryStorage};
use od_host::coordinator::types::{
    AuthRequestId, CallerId, CallerPermissions, CancelError, CompoundStep, ConnectionGeneration,
    ConnectionHandle, CoordinatorConfig, DeviceId, DrainToken, JobId, JobSpec, RouteCapabilities,
    RouteId, RouteKind, RouteSelection, TerminalOutcome, WriteId,
};
use od_host::coordinator::{Coordinator, CoordinatorEffect, CoordinatorEvent};

/// Terminal outcome summary excluding raw payload/key material.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TerminalTag {
    Completed { step_count: usize },
    CancelledBeforeSubmission,
    Cancelled { uncertain: bool },
    Rejected(String),
    TimedOut { phase: String, uncertain: bool },
    Disconnected { uncertain: bool },
    Failed { reason: String, uncertain: bool },
    UnknownDeviceOutcome { reason: String },
}

impl TerminalTag {
    pub fn from_outcome(outcome: &TerminalOutcome) -> Self {
        match outcome {
            TerminalOutcome::Completed(res) => Self::Completed {
                step_count: res.steps.len(),
            },
            TerminalOutcome::CancelledBeforeSubmission => Self::CancelledBeforeSubmission,
            TerminalOutcome::Cancelled {
                outcome_uncertain, ..
            } => Self::Cancelled {
                uncertain: *outcome_uncertain,
            },
            TerminalOutcome::Rejected(r) => Self::Rejected(format!("{r:?}")),
            TerminalOutcome::TimedOut {
                phase,
                outcome_uncertain,
                ..
            } => Self::TimedOut {
                phase: format!("{phase:?}"),
                uncertain: *outcome_uncertain,
            },
            TerminalOutcome::Disconnected {
                outcome_uncertain, ..
            } => Self::Disconnected {
                uncertain: *outcome_uncertain,
            },
            TerminalOutcome::Failed {
                reason,
                outcome_uncertain,
                ..
            } => Self::Failed {
                reason: format!("{reason:?}"),
                uncertain: *outcome_uncertain,
            },
            TerminalOutcome::UnknownDeviceOutcome { reason, .. } => Self::UnknownDeviceOutcome {
                reason: reason.clone(),
            },
        }
    }
}

/// Redacted, exhaustively typed mirror of [`CoordinatorEffect`].
///
/// Exhaustively matching `CoordinatorEffect` ensures adding a new effect variant
/// forces a compile error here until trace recording is explicitly reviewed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecordedEffect {
    Connect {
        device_id: DeviceId,
        route_id: RouteId,
        generation: ConnectionGeneration,
        is_ble: bool,
    },
    CancelConnect {
        device_id: DeviceId,
        generation: ConnectionGeneration,
    },
    Disconnect {
        device_id: DeviceId,
        handle: ConnectionHandle,
        generation: ConnectionGeneration,
    },
    Transmit {
        device_id: DeviceId,
        handle: ConnectionHandle,
        generation: ConnectionGeneration,
        write_id: WriteId,
        opcode_hi: Option<u8>,
        opcode_lo: Option<u8>,
        len: usize,
    },
    RetireReceivePath {
        device_id: DeviceId,
        handle: ConnectionHandle,
        generation: ConnectionGeneration,
    },
    BeginOrderedDrain {
        device_id: DeviceId,
        handle: ConnectionHandle,
        generation: ConnectionGeneration,
        drain_token: DrainToken,
    },
    StartAuth {
        device_id: DeviceId,
        generation: ConnectionGeneration,
        request_id: AuthRequestId,
    },
    JobTerminal {
        job_id: JobId,
        outcome: TerminalTag,
    },
}

pub fn record_effect(effect: &CoordinatorEffect) -> RecordedEffect {
    match effect {
        CoordinatorEffect::Connect {
            device_id,
            route_id,
            route_kind,
            generation,
        } => RecordedEffect::Connect {
            device_id: *device_id,
            route_id: *route_id,
            generation: *generation,
            is_ble: matches!(route_kind, RouteKind::Ble { .. }),
        },
        CoordinatorEffect::CancelConnect {
            device_id,
            generation,
        } => RecordedEffect::CancelConnect {
            device_id: *device_id,
            generation: *generation,
        },
        CoordinatorEffect::Disconnect {
            device_id,
            handle,
            generation,
        } => RecordedEffect::Disconnect {
            device_id: *device_id,
            handle: *handle,
            generation: *generation,
        },
        CoordinatorEffect::Transmit {
            device_id,
            handle,
            generation,
            write_id,
            frame,
        } => RecordedEffect::Transmit {
            device_id: *device_id,
            handle: *handle,
            generation: *generation,
            write_id: *write_id,
            opcode_hi: frame.first().copied(),
            opcode_lo: frame.get(1).copied(),
            len: frame.len(),
        },
        CoordinatorEffect::RetireReceivePath {
            device_id,
            handle,
            generation,
        } => RecordedEffect::RetireReceivePath {
            device_id: *device_id,
            handle: *handle,
            generation: *generation,
        },
        CoordinatorEffect::BeginOrderedDrain {
            device_id,
            handle,
            generation,
            drain_token,
        } => RecordedEffect::BeginOrderedDrain {
            device_id: *device_id,
            handle: *handle,
            generation: *generation,
            drain_token: *drain_token,
        },
        CoordinatorEffect::StartAuth {
            device_id,
            generation,
            request_id,
        } => RecordedEffect::StartAuth {
            device_id: *device_id,
            generation: *generation,
            request_id: *request_id,
        },
        CoordinatorEffect::JobTerminal { job_id, outcome } => RecordedEffect::JobTerminal {
            job_id: *job_id,
            outcome: TerminalTag::from_outcome(outcome),
        },
    }
}

/// Ordered trace entry emitted by [`CoordTraceHarness`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TraceEntry {
    Input { now_ms: u64, label: String },
    Effect { now_ms: u64, effect: RecordedEffect },
}

/// Deterministic single-threaded trace harness over `Coordinator<MemoryStorage>`.
pub struct CoordTraceHarness {
    pub clock: FakeClock,
    pub coord: Coordinator<MemoryStorage>,
    pub auth: FakeAuthenticator,
    entries: Vec<TraceEntry>,
}

impl CoordTraceHarness {
    pub fn new(config: CoordinatorConfig) -> Self {
        Self {
            clock: FakeClock::new(0),
            coord: Coordinator::new(config, MemoryStorage::default()),
            auth: FakeAuthenticator::always_succeed(None),
            entries: Vec::new(),
        }
    }

    pub fn set_now(&mut self, now_ms: u64) {
        let delta = now_ms.saturating_sub(self.clock.now_ms());
        self.clock.advance(delta);
    }

    pub fn register_ble_device(&mut self, mac: [u8; 6], name: &str) -> (DeviceId, RouteId) {
        let now_ms = self.clock.now_ms();
        let obs = DiscoveryObservation {
            route_kind: RouteKind::Ble {
                address: Some(mac),
                peripheral_id: format!(
                    "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
                    mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
                ),
            },
            route_caps: RouteCapabilities::default(),
            display_name: Some(name.to_owned()),
            hardware_key: Some(HardwareKey::MacAddress(mac)),
            target_hint: None,
            panel_hint: None,
            payload: DiscoveryPayload::None,
        };
        let _ = self.coord.ingest_discovery_at(now_ms, obs);
        let snap = self.coord.snapshot();
        let dev = snap
            .devices
            .iter()
            .find(|d| d.display_name.as_deref() == Some(name))
            .expect("ingested device present in snapshot");
        (dev.device_id, dev.routes[0].route_id)
    }

    pub fn submit_read_ident(&mut self, caller: &str, device_id: DeviceId) -> JobId {
        let now_ms = self.clock.now_ms();
        self.entries.push(TraceEntry::Input {
            now_ms,
            label: format!("submit_read_ident(caller={caller},dev={})", device_id.0),
        });
        let job_id = self
            .coord
            .submit_job(
                now_ms,
                CallerId::new(caller),
                CallerPermissions::default(),
                device_id,
                RouteSelection::Automatic,
                JobSpec::Compound {
                    steps: vec![CompoundStep::ReadIdent],
                },
            )
            .expect("submit_read_ident accepted");
        self.poll_and_record();
        job_id
    }

    pub fn cancel(&mut self, caller: &str, job_id: JobId) -> Result<(), CancelError> {
        let now_ms = self.clock.now_ms();
        self.entries.push(TraceEntry::Input {
            now_ms,
            label: format!("cancel(caller={caller},job={})", job_id.0),
        });
        let effects = self
            .coord
            .cancel_job(now_ms, &CallerId::new(caller), job_id)?;
        self.record_effects(now_ms, &effects);
        self.poll_and_record();
        Ok(())
    }

    pub fn handle_event(&mut self, label: impl Into<String>, event: CoordinatorEvent) {
        let now_ms = self.clock.now_ms();
        self.entries.push(TraceEntry::Input {
            now_ms,
            label: label.into(),
        });
        let effects = self
            .coord
            .step_turn(now_ms, Some(event), &mut self.auth)
            .effects
            .into_vec();
        self.record_effects(now_ms, &effects);
    }

    pub fn poll_timers(&mut self) {
        let now_ms = self.clock.now_ms();
        self.entries.push(TraceEntry::Input {
            now_ms,
            label: "poll_timers".to_owned(),
        });
        let effects = self.coord.poll_timers(now_ms);
        self.record_effects(now_ms, &effects);
    }

    pub fn poll_and_record(&mut self) -> Vec<CoordinatorEffect> {
        let now_ms = self.clock.now_ms();
        let effects = self
            .coord
            .step_turn(now_ms, None, &mut self.auth)
            .effects
            .into_vec();
        self.record_effects(now_ms, &effects);
        effects
    }

    fn record_effects(&mut self, now_ms: u64, effects: &[CoordinatorEffect]) {
        for eff in effects {
            self.entries.push(TraceEntry::Effect {
                now_ms,
                effect: record_effect(eff),
            });
        }
    }

    pub fn entries(&self) -> &[TraceEntry] {
        &self.entries
    }

    pub fn effects_only(&self) -> Vec<RecordedEffect> {
        self.entries
            .iter()
            .filter_map(|e| match e {
                TraceEntry::Effect { effect, .. } => Some(effect.clone()),
                TraceEntry::Input { .. } => None,
            })
            .collect()
    }

    pub fn next_deadline(&self) -> Option<u64> {
        self.coord.next_deadline()
    }
}

/// Strictly compares effect sequences preserving exact order and multiplicity.
pub fn assert_effects_exact(actual: &[RecordedEffect], expected: &[RecordedEffect]) {
    assert_eq!(
        actual, expected,
        "trace effect sequence mismatch (order and multiplicity are significant)"
    );
}
