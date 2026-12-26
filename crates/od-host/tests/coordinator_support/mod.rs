#![allow(dead_code, unused_imports)]

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Waker};

use od_host::coordinator::async_adapter::{
    LocalCoordinatorDriver, NativeCoordinatorDriver, NativeJobHandle, NativeProgressStream,
};
use od_host::coordinator::identity::{DiscoveryObservation, DiscoveryPayload, HardwareKey};
use od_host::coordinator::ports::{Clock, FakeAuthenticator, FakeClock, MemoryStorage, Storage};
use od_host::coordinator::types::{
    BrowserCapabilities, CallerId, CallerPermissions, CancelError, CompoundStep,
    ConnectionGeneration, ConnectionHandle, CoordinatorConfig, FailureReason, JobId, JobSpec,
    JobStage, RejectReason, ResultLookup, RouteCapabilities, RouteId, RouteKind, RouteSelection,
    StepResult, TerminalOutcome, TimeoutPhase, UploadImageSpec, UploadRefreshMode, WriteMode,
};
use od_host::coordinator::{Coordinator, CoordinatorEffect, CoordinatorEvent};
use od_proto::direct::{DirectSecurity, TransferCapabilities, TransferRoute};
use od_proto::generated::wire_constants as wire;
use od_proto::identity::FirmwareTarget;
use od_proto::response::{ResponseDecoder, SessionPhase};

pub fn assert_send<T: Send>() {}

pub fn valid_flex_config_chunk() -> Vec<u8> {
    let mut flex_buf = [0u8; 128];
    let mut builder = od_proto::config::FlexBuilder::new(&mut flex_buf).unwrap();
    let mut d = od_proto::generated::tlv_schema::DisplayConfig::zeroed();
    d.set_instance_number(0);
    d.set_pixel_width(296);
    d.set_pixel_height(128);
    d.set_partial_update_support(1);
    d.set_transmission_modes(
        (wire::OD_TRANSMISSION_MODE_PIPE_WRITE | wire::OD_TRANSMISSION_MODE_STREAMING_DECOMPRESSION)
            as u8,
    );
    builder.push(&d).unwrap();
    let flex_bytes = builder.finish().unwrap();
    let mut chunk0 = vec![wire::RESP_ACK as u8, wire::CMD_CONFIG_READ as u8, 0, 0];
    chunk0.extend_from_slice(&(flex_bytes.len() as u16).to_le_bytes());
    chunk0.extend_from_slice(flex_bytes);
    chunk0
}

pub fn find_connect(effects: &[CoordinatorEffect]) -> (RouteId, ConnectionGeneration) {
    effects
        .iter()
        .find_map(|e| match *e {
            CoordinatorEffect::Connect {
                route_id,
                generation,
                ..
            } => Some((route_id, generation)),
            _ => None,
        })
        .unwrap_or_else(|| panic!("expected Connect effect, got {effects:?}"))
}

pub fn ble_route(id: &str) -> RouteKind {
    RouteKind::Ble {
        address: Some([0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x01]),
        peripheral_id: id.to_string(),
    }
}

pub fn lan_route(host: &str) -> RouteKind {
    RouteKind::Lan {
        host: host.to_string(),
        port: 9000,
    }
}

pub fn upload_spec(bytes: Vec<u8>, require_auth: bool) -> UploadImageSpec {
    UploadImageSpec {
        frame_bytes: bytes,
        width: 8,
        height: 8,
        want_partial: false,
        partial_rect: None,
        new_etag: None,
        refresh_mode: UploadRefreshMode::Full,
        prefer_compression: true,
        require_auth,
        security: DirectSecurity::Plaintext,
        drive_mode: None,
    }
}

pub fn pipe_start_ack_le(max_frame: u16) -> Vec<u8> {
    pipe_start_ack_le_flags(max_frame, 0)
}

pub fn pipe_start_ack_le_flags(max_frame: u16, resp_flags: u8) -> Vec<u8> {
    let mut f = vec![
        wire::RESP_ACK as u8,
        wire::CMD_PIPE_WRITE_START as u8,
        1, // version
        4, // max_window
        1, // max_ack_every
    ];
    f.extend_from_slice(&max_frame.to_le_bytes());
    f.push(resp_flags);
    assert!(
        ResponseDecoder::decode(
            wire::CommandOpcode(wire::CMD_PIPE_WRITE_START as u16),
            SessionPhase::Reply,
            &f
        )
        .is_ok(),
        "pipe_start_ack_le_flags produced invalid wire frame"
    );
    f
}

pub fn pipe_sack_le(highest: u8, mask: u32) -> Vec<u8> {
    let mut f = vec![
        wire::RESP_ACK as u8,
        wire::CMD_PIPE_WRITE_DATA as u8,
        highest,
    ];
    f.extend_from_slice(&mask.to_le_bytes());
    assert!(
        ResponseDecoder::decode(
            wire::CommandOpcode(wire::CMD_PIPE_WRITE_DATA as u16),
            SessionPhase::Reply,
            &f
        )
        .is_ok(),
        "pipe_sack_le produced invalid wire frame"
    );
    f
}

pub fn pipe_end_ack() -> Vec<u8> {
    let f = vec![wire::RESP_ACK as u8, wire::CMD_PIPE_WRITE_END as u8];
    assert!(
        ResponseDecoder::decode(
            wire::CommandOpcode(wire::CMD_PIPE_WRITE_END as u16),
            SessionPhase::PipeEnd,
            &f
        )
        .is_ok(),
        "pipe_end_ack produced invalid wire frame"
    );
    f
}

pub fn pipe_refresh_complete() -> Vec<u8> {
    let f = vec![
        wire::RESP_ACK as u8,
        wire::RESP_DIRECT_WRITE_REFRESH_SUCCESS as u8,
    ];
    assert!(
        ResponseDecoder::decode(
            wire::CommandOpcode(wire::CMD_PIPE_WRITE_END as u16),
            SessionPhase::Refresh,
            &f
        )
        .is_ok(),
        "pipe_refresh_complete produced invalid wire frame"
    );
    f
}

pub fn poll_once<F: Future + Unpin>(fut: &mut F) -> std::task::Poll<F::Output> {
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    Pin::new(fut).poll(&mut cx)
}

pub struct CountWake(pub std::sync::atomic::AtomicUsize);

impl std::task::Wake for CountWake {
    fn wake(self: std::sync::Arc<Self>) {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

pub fn counting_waker() -> (Waker, std::sync::Arc<CountWake>) {
    let arc = std::sync::Arc::new(CountWake(std::sync::atomic::AtomicUsize::new(0)));
    (Waker::from(arc.clone()), arc)
}
