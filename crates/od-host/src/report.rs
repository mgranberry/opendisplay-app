//! Shared versioned upload timing and outcome reporting for CLI and Flutter/Android callers.

use core::fmt::Write as _;

use od_proto::generated::wire_constants as wire;
use sha2::{Digest, Sha256};

use crate::update::{
    PartialRect, UpdateError, UpdateEvent, UpdateEventKind, UpdateKind, UpdateOutcome,
};

pub const REPORT_SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClockKind {
    Simulated,
    Loopback,
    Hardware,
}

impl ClockKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Simulated => "simulated",
            Self::Loopback => "loopback",
            Self::Hardware => "hardware",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportBackend {
    Scripted,
    Ble,
    Tcp,
}

impl TransportBackend {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Scripted => "scripted",
            Self::Ble => "ble",
            Self::Tcp => "tcp",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReportOutcome {
    Completed,
    Unchanged,
    Cancelled,
    Timeout,
    Uncertain,
    Error,
}

impl ReportOutcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Unchanged => "unchanged",
            Self::Cancelled => "cancelled",
            Self::Timeout => "timeout",
            Self::Uncertain => "uncertain",
            Self::Error => "error",
        }
    }
}

/// Monotonic microsecond offsets relative to job admission (`submitted_us = 0`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TimingOffsetsUs {
    pub submitted_us: Option<u64>,
    pub first_write_us: Option<u64>,
    pub last_data_submit_us: Option<u64>,
    pub last_local_complete_us: Option<u64>,
    pub end_ack_us: Option<u64>,
    pub refresh_us: Option<u64>,
    pub terminal_us: Option<u64>,
}

/// Non-overlapping derived phase durations in microseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DerivedDurationsUs {
    pub end_to_end_us: Option<u64>,
    pub transfer_us: Option<u64>,
    pub refresh_wait_us: Option<u64>,
    pub final_drain_us: Option<u64>,
}

impl TimingOffsetsUs {
    /// Derives non-overlapping phase durations from observed offsets.
    ///
    /// Returns `None` for any phase whose start or end mark is absent.
    pub fn derive_durations(&self) -> DerivedDurationsUs {
        let end_to_end_us = self
            .submitted_us
            .zip(self.terminal_us)
            .and_then(|(s, t)| t.checked_sub(s));
        let transfer_us = self
            .first_write_us
            .zip(self.end_ack_us)
            .and_then(|(f, a)| a.checked_sub(f));
        let refresh_wait_us = self
            .end_ack_us
            .zip(self.refresh_us)
            .and_then(|(a, r)| r.checked_sub(a));
        let final_drain_us = self
            .refresh_us
            .zip(self.last_local_complete_us)
            .map(|(r, l)| l.saturating_sub(r));
        DerivedDurationsUs {
            end_to_end_us,
            transfer_us,
            refresh_wait_us,
            final_drain_us,
        }
    }
}

/// Single wire/lifecycle timing mark recorded during discovery, probe, and upload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandTimingEvent {
    pub offset_us: u64,
    pub dir: &'static str,
    pub label: &'static str,
    pub bytes: usize,
}

/// Maps a wire frame (`[0x00|0xFF, opcode, ...]`) to a readable command/response label.
pub fn opcode_label(dir: &str, frame: &[u8]) -> &'static str {
    let b0 = frame.first().copied().map(u32::from).unwrap_or(0);
    let op = frame.get(1).copied().map(u32::from).unwrap_or(0);
    if dir == "rx" {
        if b0 == wire::RESP_NACK {
            return match op {
                wire::CMD_READ_IDENT => "NACK_READ_IDENT",
                wire::CMD_CONFIG_READ => "NACK_CONFIG_READ",
                wire::CMD_DIRECT_WRITE_START => "NACK_DIRECT_START",
                wire::CMD_DRIVE_WRITE_START => "NACK_DRIVE_START",
                wire::CMD_PARTIAL_WRITE_START => "NACK_PARTIAL_START",
                wire::CMD_DIRECT_WRITE_DATA => "NACK_DIRECT_DATA",
                wire::CMD_DIRECT_WRITE_END => "NACK_DIRECT_END",
                wire::CMD_PIPE_WRITE_START => "NACK_PIPE_START",
                wire::CMD_PIPE_WRITE_DATA => "NACK_PIPE_DATA",
                wire::CMD_PIPE_WRITE_END => "NACK_PIPE_END",
                _ => "NACK_OTHER",
            };
        }
        return match op {
            wire::CMD_READ_IDENT => "READ_IDENT_ACK",
            wire::CMD_CONFIG_READ => "CONFIG_READ_ACK",
            wire::CMD_DIRECT_WRITE_START => "DIRECT_START_ACK",
            wire::CMD_DRIVE_WRITE_START => "DRIVE_START_ACK",
            wire::CMD_PARTIAL_WRITE_START => "PARTIAL_START_ACK",
            wire::CMD_DIRECT_WRITE_END => "DIRECT_END_ACK",
            wire::CMD_PIPE_WRITE_START => "PIPE_START_ACK",
            wire::CMD_PIPE_WRITE_DATA => "PIPE_SACK",
            wire::CMD_PIPE_WRITE_END => "PIPE_END_ACK",
            wire::RESP_DIRECT_WRITE_REFRESH_SUCCESS => "REFRESH_SUCCESS",
            wire::RESP_DIRECT_WRITE_REFRESH_TIMEOUT => "REFRESH_TIMEOUT",
            _ => "RX_OTHER",
        };
    }
    match op {
        wire::CMD_READ_IDENT => "READ_IDENT",
        wire::CMD_CONFIG_READ => "CONFIG_READ",
        wire::CMD_DIRECT_WRITE_START => "DIRECT_START",
        wire::CMD_DRIVE_WRITE_START => "DRIVE_START",
        wire::CMD_PARTIAL_WRITE_START => "PARTIAL_START",
        wire::CMD_DIRECT_WRITE_DATA => "DIRECT_DATA",
        wire::CMD_DIRECT_WRITE_END => "DIRECT_END",
        wire::CMD_PIPE_WRITE_START => "PIPE_START",
        wire::CMD_PIPE_WRITE_DATA => "PIPE_DATA",
        wire::CMD_PIPE_WRITE_END => "PIPE_END",
        _ => "TX_OTHER",
    }
}

/// Maximum number of recent wire command trace entries retained per upload attempt.
pub const MAX_COMMAND_TRACE_EVENTS: usize = 128;

/// Transport-level counters and timing marks captured for one upload attempt.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TransportMetrics {
    pub first_write_us: Option<u64>,
    pub last_data_submit_us: Option<u64>,
    pub last_local_complete_us: Option<u64>,
    pub end_ack_us: Option<u64>,
    pub refresh_us: Option<u64>,
    pub image_writes: usize,
    pub encoded_bytes: usize,
    pub delivered_bytes: Vec<u8>,
    pub command_trace: Vec<CommandTimingEvent>,
}

impl TransportMetrics {
    /// Records a wire command timing event while bounding `command_trace` to the
    /// most recent [`MAX_COMMAND_TRACE_EVENTS`] entries.
    pub fn record_command(&mut self, event: CommandTimingEvent) {
        if self.command_trace.len() >= MAX_COMMAND_TRACE_EVENTS {
            let drop_n = self.command_trace.len() + 1 - MAX_COMMAND_TRACE_EVENTS;
            self.command_trace.drain(..drop_n);
        }
        self.command_trace.push(event);
    }
}

/// How a LAN/BLE target endpoint was resolved before connecting (`OD-32`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiscoveryMethod {
    Explicit,
    Mdns,
}

impl DiscoveryMethod {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Explicit => "explicit",
            Self::Mdns => "mdns",
        }
    }
}

/// Separate discovery, service port, timing, and advertised identity metadata
/// recorded for LAN / mDNS resolution (`OD-32`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveryReportInfo {
    pub method: DiscoveryMethod,
    pub resolved_host: String,
    pub service_port: u16,
    pub discovery_us: u64,
    pub advertised_mac: Option<String>,
    pub instance_name: Option<String>,
}

/// Versioned JSONL attempt record shared across CLI and mobile/Flutter clients.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UploadAttemptReport {
    pub schema_version: u32,
    pub run_id: u64,
    pub seed_run_id: Option<u64>,
    pub client: String,
    pub transport: TransportBackend,
    pub clock_kind: ClockKind,
    pub device_id: String,
    pub discovery: Option<DiscoveryReportInfo>,
    pub fixture_id: Option<String>,
    pub requested_kind: UpdateKind,
    pub confirmed_kind: Option<UpdateKind>,
    pub unchanged: bool,
    pub affected_bounds: Option<PartialRect>,
    pub committed_etag: Option<u32>,
    pub raw_bytes: usize,
    pub encoded_bytes: usize,
    pub image_writes: usize,
    pub retransmissions: u32,
    pub output_sha256: Option<String>,
    pub offsets_us: TimingOffsetsUs,
    pub durations_us: DerivedDurationsUs,
    pub outcome: ReportOutcome,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    pub command_trace: Vec<CommandTimingEvent>,
}

impl UploadAttemptReport {
    /// Builds a versioned report from a completed or failed [`crate::update::Display::update`] call.
    #[allow(clippy::too_many_arguments)]
    pub fn from_update_result(
        client: impl Into<String>,
        transport: TransportBackend,
        clock_kind: ClockKind,
        device_id: impl Into<String>,
        fixture_id: Option<String>,
        seed_run_id: Option<u64>,
        requested_kind: UpdateKind,
        raw_bytes: usize,
        result: &Result<UpdateOutcome, UpdateError>,
        events: &[UpdateEvent],
        metrics: &TransportMetrics,
    ) -> Self {
        let terminal_event = events.last();
        let run_id = match result {
            Ok(out) => out.run_id.0,
            Err(_) => terminal_event.map_or(0, |e| e.run_id.0),
        };
        let submitted_us = events
            .iter()
            .find(|e| e.run_id.0 == run_id && matches!(e.kind, UpdateEventKind::Submitted))
            .map(|e| e.offset_us)
            .or(Some(0));
        let terminal_us = events
            .iter()
            .rev()
            .find(|e| {
                e.run_id.0 == run_id
                    && matches!(
                        e.kind,
                        UpdateEventKind::Completed(_)
                            | UpdateEventKind::Cancelled
                            | UpdateEventKind::Failed(_)
                    )
            })
            .map(|e| e.offset_us);

        let offsets_us = TimingOffsetsUs {
            submitted_us,
            first_write_us: metrics.first_write_us,
            last_data_submit_us: metrics.last_data_submit_us,
            last_local_complete_us: metrics.last_local_complete_us,
            end_ack_us: metrics.end_ack_us,
            refresh_us: metrics.refresh_us,
            terminal_us,
        };
        let durations_us = offsets_us.derive_durations();

        let (
            outcome,
            confirmed_kind,
            unchanged,
            affected_bounds,
            committed_etag,
            retransmissions,
            error_code,
            error_message,
        ) = match result {
            Ok(out) => (
                if out.unchanged {
                    ReportOutcome::Unchanged
                } else {
                    ReportOutcome::Completed
                },
                Some(out.confirmed_kind),
                out.unchanged,
                out.affected_bounds,
                out.committed_etag,
                out.retransmissions,
                None,
                None,
            ),
            Err(err) => {
                let (outcome, code) = classify_error(err);
                (
                    outcome,
                    None,
                    false,
                    None,
                    None,
                    0,
                    Some(code.to_string()),
                    Some(err.to_string()),
                )
            }
        };

        let output_sha256 = if metrics.delivered_bytes.is_empty() {
            None
        } else {
            Some(sha256_hex(&metrics.delivered_bytes))
        };

        Self {
            schema_version: REPORT_SCHEMA_VERSION,
            run_id,
            seed_run_id,
            client: client.into(),
            transport,
            clock_kind,
            device_id: device_id.into(),
            discovery: None,
            fixture_id,
            requested_kind,
            confirmed_kind,
            unchanged,
            affected_bounds,
            committed_etag,
            raw_bytes,
            encoded_bytes: metrics.encoded_bytes,
            image_writes: metrics.image_writes,
            retransmissions,
            output_sha256,
            offsets_us,
            durations_us,
            outcome,
            error_code,
            error_message,
            command_trace: metrics.command_trace.clone(),
        }
    }

    /// Builds a report for a pre-submission rejection (no transport writes performed).
    #[allow(clippy::too_many_arguments)]
    pub fn from_pre_error(
        client: impl Into<String>,
        transport: TransportBackend,
        clock_kind: ClockKind,
        device_id: impl Into<String>,
        fixture_id: Option<String>,
        requested_kind: UpdateKind,
        error_code: impl Into<String>,
        error_message: impl Into<String>,
    ) -> Self {
        let offsets_us = TimingOffsetsUs {
            submitted_us: Some(0),
            terminal_us: Some(0),
            ..TimingOffsetsUs::default()
        };
        Self {
            schema_version: REPORT_SCHEMA_VERSION,
            run_id: 0,
            seed_run_id: None,
            client: client.into(),
            transport,
            clock_kind,
            device_id: device_id.into(),
            discovery: None,
            fixture_id,
            requested_kind,
            confirmed_kind: None,
            unchanged: false,
            affected_bounds: None,
            committed_etag: None,
            raw_bytes: 0,
            encoded_bytes: 0,
            image_writes: 0,
            retransmissions: 0,
            output_sha256: None,
            offsets_us,
            durations_us: offsets_us.derive_durations(),
            outcome: ReportOutcome::Error,
            error_code: Some(error_code.into()),
            error_message: Some(error_message.into()),
            command_trace: Vec::new(),
        }
    }

    /// Attaches LAN/mDNS target discovery, service port, timing, and identity metadata (`OD-32`).
    #[must_use]
    pub fn with_discovery(mut self, discovery: DiscoveryReportInfo) -> Self {
        self.discovery = Some(discovery);
        self
    }

    /// Serializes this report as one single-line JSON object (for JSONL output).
    pub fn to_json_line(&self) -> String {
        let mut out = String::with_capacity(512);
        out.push('{');
        let _ = write!(out, "\"schema_version\":{},", self.schema_version);
        let _ = write!(out, "\"run_id\":{},", self.run_id);
        push_opt_u64(&mut out, "seed_run_id", self.seed_run_id);
        out.push(',');
        push_str(&mut out, "client", &self.client);
        out.push(',');
        push_str(&mut out, "transport", self.transport.as_str());
        out.push(',');
        push_str(&mut out, "clock_kind", self.clock_kind.as_str());
        out.push(',');
        push_str(&mut out, "device_id", &self.device_id);
        out.push(',');
        if let Some(disc) = &self.discovery {
            out.push_str("\"discovery\":{");
            push_str(&mut out, "method", disc.method.as_str());
            out.push(',');
            push_str(&mut out, "resolved_host", &disc.resolved_host);
            out.push(',');
            let _ = write!(out, "\"service_port\":{},", disc.service_port);
            let _ = write!(out, "\"discovery_us\":{},", disc.discovery_us);
            push_opt_str(&mut out, "advertised_mac", disc.advertised_mac.as_deref());
            out.push(',');
            push_opt_str(&mut out, "instance_name", disc.instance_name.as_deref());
            out.push_str("},");
        }
        push_opt_str(&mut out, "fixture_id", self.fixture_id.as_deref());
        out.push(',');
        push_str(&mut out, "requested_kind", kind_str(self.requested_kind));
        out.push(',');
        push_opt_str(
            &mut out,
            "confirmed_kind",
            self.confirmed_kind.map(kind_str),
        );
        out.push(',');
        let _ = write!(out, "\"unchanged\":{},", self.unchanged);
        push_opt_rect(&mut out, "affected_bounds", self.affected_bounds);
        out.push(',');
        push_opt_u64(
            &mut out,
            "committed_etag",
            self.committed_etag.map(u64::from),
        );
        out.push(',');
        let _ = write!(out, "\"raw_bytes\":{},", self.raw_bytes);
        let _ = write!(out, "\"encoded_bytes\":{},", self.encoded_bytes);
        let _ = write!(out, "\"image_writes\":{},", self.image_writes);
        let _ = write!(out, "\"retransmissions\":{},", self.retransmissions);
        push_opt_str(&mut out, "output_sha256", self.output_sha256.as_deref());
        out.push(',');
        out.push_str("\"offsets_us\":{");
        push_opt_u64(&mut out, "submitted_us", self.offsets_us.submitted_us);
        out.push(',');
        push_opt_u64(&mut out, "first_write_us", self.offsets_us.first_write_us);
        out.push(',');
        push_opt_u64(
            &mut out,
            "last_data_submit_us",
            self.offsets_us.last_data_submit_us,
        );
        out.push(',');
        push_opt_u64(
            &mut out,
            "last_local_complete_us",
            self.offsets_us.last_local_complete_us,
        );
        out.push(',');
        push_opt_u64(&mut out, "end_ack_us", self.offsets_us.end_ack_us);
        out.push(',');
        push_opt_u64(&mut out, "refresh_us", self.offsets_us.refresh_us);
        out.push(',');
        push_opt_u64(&mut out, "terminal_us", self.offsets_us.terminal_us);
        out.push_str("},");
        out.push_str("\"durations_us\":{");
        push_opt_u64(&mut out, "end_to_end_us", self.durations_us.end_to_end_us);
        out.push(',');
        push_opt_u64(&mut out, "transfer_us", self.durations_us.transfer_us);
        out.push(',');
        push_opt_u64(
            &mut out,
            "refresh_wait_us",
            self.durations_us.refresh_wait_us,
        );
        out.push(',');
        push_opt_u64(&mut out, "final_drain_us", self.durations_us.final_drain_us);
        out.push_str("},");
        push_str(&mut out, "outcome", self.outcome.as_str());
        out.push(',');
        push_opt_str(&mut out, "error_code", self.error_code.as_deref());
        out.push(',');
        push_opt_str(&mut out, "error_message", self.error_message.as_deref());
        out.push(',');
        out.push_str("\"command_trace\":[");
        for (idx, ev) in self.command_trace.iter().enumerate() {
            if idx > 0 {
                out.push(',');
            }
            let _ = write!(
                out,
                "{{\"offset_us\":{},\"dir\":{},\"label\":{},\"bytes\":{}}}",
                ev.offset_us,
                json_escape(ev.dir),
                json_escape(ev.label),
                ev.bytes
            );
        }
        out.push_str("]}");
        out
    }

    /// Formats a concise human-readable summary line for interactive CLI output.
    pub fn format_human_summary(&self) -> String {
        let mut s = format!(
            "run={} device={} fixture={} mode={} outcome={} writes={} retx={} raw={}B encoded={}B",
            self.run_id,
            self.device_id,
            self.fixture_id.as_deref().unwrap_or("-"),
            kind_str(self.requested_kind),
            self.outcome.as_str(),
            self.image_writes,
            self.retransmissions,
            self.raw_bytes,
            self.encoded_bytes,
        );
        if let Some(disc) = &self.discovery {
            let _ = write!(
                s,
                " discovery={} endpoint={}:{} discovery_us={}",
                disc.method.as_str(),
                disc.resolved_host,
                disc.service_port,
                disc.discovery_us
            );
            if let Some(mac) = &disc.advertised_mac {
                let _ = write!(s, " mac={mac}");
            }
        }
        if let Some(transfer) = self.durations_us.transfer_us {
            let _ = write!(s, " transfer={}us", transfer);
        }
        if let Some(refresh) = self.durations_us.refresh_wait_us {
            let _ = write!(s, " refresh={}us", refresh);
        }
        if let Some(e2e) = self.durations_us.end_to_end_us {
            let _ = write!(s, " e2e={}us", e2e);
        }
        if let Some(etag) = self.committed_etag {
            let _ = write!(s, " etag=0x{etag:08x}");
        }
        if let Some(err) = &self.error_code {
            let _ = write!(s, " error={err}");
        }
        s
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    hex_encode(&digest)
}

pub fn hex_encode(bytes: &[u8]) -> String {
    let mut hex = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

/// Hardware-free render-only preview and canonical hash report (`OD-119`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderOnlyReport {
    pub schema_version: u32,
    pub device_id: Option<String>,
    pub source: String,
    pub width: u16,
    pub height: u16,
    pub color_scheme: String,
    pub palette_id: String,
    pub palette_sha256: Option<String>,
    pub canonical_pixels_len: usize,
    pub canonical_sha256: String,
    pub packed_bytes: usize,
    pub output_sha256: String,
    pub fingerprint: String,
    pub preview_path: Option<String>,
    pub preview_sha256: Option<String>,
}

impl RenderOnlyReport {
    pub fn to_json_line(&self) -> String {
        let mut out = String::with_capacity(512);
        out.push('{');
        let _ = write!(out, "\"schema_version\":{},", self.schema_version);
        push_str(&mut out, "mode", "render_only");
        out.push(',');
        push_str(&mut out, "outcome", "rendered");
        out.push(',');
        push_opt_str(&mut out, "device_id", self.device_id.as_deref());
        out.push(',');
        push_str(&mut out, "source", &self.source);
        out.push(',');
        let _ = write!(out, "\"width\":{},\"height\":{},", self.width, self.height);
        push_str(&mut out, "color_scheme", &self.color_scheme);
        out.push(',');
        push_str(&mut out, "palette_id", &self.palette_id);
        out.push(',');
        push_opt_str(&mut out, "palette_sha256", self.palette_sha256.as_deref());
        out.push(',');
        let _ = write!(
            out,
            "\"canonical_pixels_len\":{},",
            self.canonical_pixels_len
        );
        push_str(&mut out, "canonical_sha256", &self.canonical_sha256);
        out.push(',');
        let _ = write!(out, "\"packed_bytes\":{},", self.packed_bytes);
        push_str(&mut out, "output_sha256", &self.output_sha256);
        out.push(',');
        push_str(&mut out, "fingerprint", &self.fingerprint);
        out.push(',');
        push_opt_str(&mut out, "preview_path", self.preview_path.as_deref());
        out.push(',');
        push_opt_str(&mut out, "preview_sha256", self.preview_sha256.as_deref());
        out.push('}');
        out
    }

    pub fn format_human_summary(&self) -> String {
        let mut s = format!(
            "mode=render_only source={} panel={}x{} scheme={} palette={} packed={}B output_sha256={} fingerprint={}",
            self.source,
            self.width,
            self.height,
            self.color_scheme,
            self.palette_id,
            self.packed_bytes,
            self.output_sha256,
            self.fingerprint
        );
        if let Some(path) = &self.preview_path {
            let _ = write!(s, " preview={path}");
        }
        s
    }
}

pub fn json_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 2);
    out.push('"');
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn kind_str(kind: UpdateKind) -> &'static str {
    match kind {
        UpdateKind::Full => "full",
        UpdateKind::Fast => "fast",
        UpdateKind::Partial => "partial",
    }
}

fn classify_error(err: &UpdateError) -> (ReportOutcome, &'static str) {
    match err {
        UpdateError::Cancelled => (ReportOutcome::Cancelled, "cancelled"),
        UpdateError::Timeout => (ReportOutcome::Timeout, "timeout"),
        UpdateError::UncertainOutcome(_) => (ReportOutcome::Uncertain, "uncertain_outcome"),
        UpdateError::Unsupported(_) => (ReportOutcome::Error, "unsupported"),
        UpdateError::MissingBaseline => (ReportOutcome::Error, "missing_baseline"),
        UpdateError::StaleBaseline => (ReportOutcome::Error, "stale_baseline"),
        UpdateError::InvalidSource(_) => (ReportOutcome::Error, "invalid_source"),
        UpdateError::InvalidRect(_) => (ReportOutcome::Error, "invalid_rect"),
        UpdateError::AuthRequired(_) => (ReportOutcome::Error, "auth_required"),
        UpdateError::Transport(_) => (ReportOutcome::Error, "transport"),
    }
}

fn push_str(out: &mut String, key: &str, val: &str) {
    let _ = write!(out, "\"{key}\":{}", json_escape(val));
}

fn push_opt_str(out: &mut String, key: &str, val: Option<&str>) {
    match val {
        Some(v) => push_str(out, key, v),
        None => {
            let _ = write!(out, "\"{key}\":null");
        }
    }
}

fn push_opt_u64(out: &mut String, key: &str, val: Option<u64>) {
    match val {
        Some(v) => {
            let _ = write!(out, "\"{key}\":{v}");
        }
        None => {
            let _ = write!(out, "\"{key}\":null");
        }
    }
}

fn push_opt_rect(out: &mut String, key: &str, rect: Option<PartialRect>) {
    match rect {
        Some(r) => {
            let _ = write!(
                out,
                "\"{key}\":{{\"x\":{},\"y\":{},\"w\":{},\"h\":{}}}",
                r.x, r.y, r.w, r.h
            );
        }
        None => {
            let _ = write!(out, "\"{key}\":null");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::UpdateRunId;

    #[test]
    fn report_includes_retransmissions_in_json_and_summary() {
        let outcome = UpdateOutcome {
            run_id: UpdateRunId(1),
            confirmed_kind: UpdateKind::Full,
            affected_bounds: None,
            committed_etag: Some(0xdeadbeef),
            unchanged: false,
            retransmissions: 3,
        };
        let events = [UpdateEvent {
            run_id: UpdateRunId(1),
            offset_us: 12_000,
            fixture_id: Some("gray4".into()),
            kind: UpdateEventKind::Completed(outcome),
        }];
        let report = UploadAttemptReport::from_update_result(
            "od-cli",
            TransportBackend::Ble,
            ClockKind::Hardware,
            "dev-1",
            Some("gray4".into()),
            None,
            UpdateKind::Full,
            100,
            &Ok(outcome),
            &events,
            &TransportMetrics {
                first_write_us: Some(1_000),
                end_ack_us: Some(8_000),
                refresh_us: Some(11_500),
                image_writes: 10,
                encoded_bytes: 50,
                ..TransportMetrics::default()
            },
        );
        let json = report.to_json_line();
        assert!(json.contains("\"image_writes\":10,\"retransmissions\":3,"));
        let summary = report.format_human_summary();
        assert!(summary.contains("writes=10 retx=3 "));
        assert!(summary.contains("transfer=7000us refresh=3500us e2e=12000us"));
    }
}
