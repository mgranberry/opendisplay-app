//! Shared transport-neutral transfer progress constants and `job_id`-keyed
//! event hub used by BLE, LAN/TCP, and future OpenDisplay transports.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant;

use crate::ble::TransferProgressEvent;
use crate::frb_generated::StreamSink;

pub(crate) const UPLOAD_PROGRESS_START: f64 = 0.25;
pub(crate) const UPLOAD_PROGRESS_END: f64 = 0.92;
pub(crate) const UPLOAD_PROGRESS_SPAN: f64 = UPLOAD_PROGRESS_END - UPLOAD_PROGRESS_START;

/// Single shared mapping from Coordinator `(sent, acknowledged, total)` byte
/// counts into the unified `(stage, fraction, sent, acked, total)` progress
/// snapshot used by BLE, LAN/TCP, and future transports.
pub(crate) fn upload_progress_phase(
    sent: u64,
    acknowledged: u64,
    total: u64,
) -> (&'static str, f64, u64, u64, u64) {
    let denom = total.max(1);
    let acked = acknowledged.min(denom);
    let sent_clamped = sent.max(acked).min(denom);
    if acked >= denom {
        (
            "refreshing",
            UPLOAD_PROGRESS_END,
            sent_clamped,
            acked,
            denom,
        )
    } else {
        let ratio = (acked as f64 / denom as f64).clamp(0.0, 1.0);
        (
            "uploading",
            UPLOAD_PROGRESS_START + ratio * UPLOAD_PROGRESS_SPAN,
            sent_clamped,
            acked,
            denom,
        )
    }
}

type ProgressSinkFn = Arc<dyn Fn(TransferProgressEvent) + Send + Sync>;

fn job_progress_sinks() -> &'static Mutex<HashMap<u64, ProgressSinkFn>> {
    static SINKS: OnceLock<Mutex<HashMap<u64, ProgressSinkFn>>> = OnceLock::new();
    SINKS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Registers a live progress event stream for any transport job (`job_id`).
pub fn open_job_progress_stream(job_id: u64, sink: StreamSink<TransferProgressEvent>) {
    let sink_fn: ProgressSinkFn = Arc::new(move |ev| {
        let _ = sink.add(ev);
    });
    job_progress_sinks()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(job_id, sink_fn);
}

#[cfg(test)]
pub(crate) fn register_test_progress_sink(
    job_id: u64,
    sink: impl Fn(TransferProgressEvent) + Send + Sync + 'static,
) {
    job_progress_sinks()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(job_id, Arc::new(sink));
}

/// RAII progress emitter for a single transport job. Removes the registered
/// stream sink automatically when dropped so completed, failed, or cancelled
/// jobs never leak sinks.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct JobProgressGuard {
    pub(crate) job_id: u64,
    started: Instant,
    pub(crate) panel_width: u16,
    pub(crate) panel_height: u16,
    pub(crate) color_scheme_wire: u8,
    pub(crate) last_fraction: f64,
    pub(crate) last_sent: u64,
    pub(crate) last_acked: u64,
    total_bytes: u64,
}

#[cfg(not(target_arch = "wasm32"))]
impl JobProgressGuard {
    pub(crate) fn new(
        job_id: u64,
        started: Instant,
        width: u16,
        height: u16,
        scheme_wire: u8,
    ) -> Self {
        Self {
            job_id,
            started,
            panel_width: width,
            panel_height: height,
            color_scheme_wire: scheme_wire,
            last_fraction: 0.0,
            last_sent: 0,
            last_acked: 0,
            total_bytes: 0,
        }
    }

    pub(crate) fn emit(&mut self, stage: &str, fraction: f64, sent: u64, acked: u64, total: u64) {
        let clamped = fraction.clamp(0.0, 1.0);
        let clamped_sent = if total > 0 { sent.min(total) } else { sent };
        let clamped_acked = acked.min(clamped_sent);
        self.last_fraction = clamped;
        self.last_sent = clamped_sent;
        self.last_acked = clamped_acked;
        if total > 0 {
            self.total_bytes = total;
        }
        let sink = job_progress_sinks()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&self.job_id)
            .cloned();
        if let Some(sink) = sink {
            let elapsed_ms = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
            sink(TransferProgressEvent {
                job_id: self.job_id,
                stage: stage.to_owned(),
                fraction: clamped,
                bytes_sent: clamped_sent,
                bytes_acked: clamped_acked,
                total_bytes: self.total_bytes,
                writes: 0,
                elapsed_ms,
                panel_width: self.panel_width,
                panel_height: self.panel_height,
                color_scheme_wire: self.color_scheme_wire,
            });
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for JobProgressGuard {
    fn drop(&mut self) {
        job_progress_sinks()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.job_id);
    }
}
