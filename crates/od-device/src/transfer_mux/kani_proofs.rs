use super::*;

const KANI_DISPLAY: DisplayConfiguration = DisplayConfiguration {
    width: 16,
    height: 8,
    color_scheme: wire::ColorScheme::Mono as u8,
    supports_partial: false,
};

/// Build a minimal valid `CMD_PIPE_WRITE_START` frame (total_size = 16, max_frame = 11 -> payload_cap = 8).
const PIPE_START_FRAME: [u8; 12] = [
    0x00,
    wire::CMD_PIPE_WRITE_START as u8,
    wire::PIPE_VERSION as u8,
    0x00, // flags (uncompressed, full)
    4,    // req_window
    2,    // req_ack_every
    11,
    0, // client_max_frame = 11 (LE) -> payload_cap = 8
    16,
    0,
    0,
    0, // total_size = 16 (LE)
];

/// Minimal valid `CMD_DRIVE_WRITE_START` frame (mode=0, refresh=Full, flags=0, reserved=0u16).
const DRIVE_START_FRAME: [u8; 7] = [
    0x00,
    wire::CMD_DRIVE_WRITE_START as u8,
    0x00, // mode
    0x00, // refresh
    0x00, // flags
    0x00,
    0x00, // reserved (u16 LE)
];

/// Helper to create a `SharedDevice<16>` with an active `Direct` upload owned by
/// `owner`, a second connected `foreign`, and a symbolically seeded `SharedCommittedEtag`.
///
/// Uses `begin_drive_write` for setup so CBMC does not symbolically execute
/// `DirectReceiver::begin_start_header` / `CommandDecoder::decode_direct` twice.
fn setup_active_direct(
    etag_cell: &'static SharedCommittedEtag,
    initial_etag: Option<u32>,
) -> (SharedDevice<16>, u32, u32) {
    let Ok(mut device) = SharedDevice::<16>::new(KANI_DISPLAY) else {
        panic!("display config valid");
    };
    let Ok(owner) = device.connect() else {
        panic!("connect owner");
    };
    let Ok(foreign) = device.connect() else {
        panic!("connect foreign");
    };
    let cfg = od_proto::direct::DriveStartConfig {
        mode: 0,
        refresh: od_proto::direct::DirectRefreshMode::Full,
        flags: 0,
        reserved: 0,
        old_etag: None,
        rect: None,
        uncompressed_size: None,
    };
    etag_cell.store(initial_etag);
    device.set_shared_etag(etag_cell);
    let prior = device.baseline_state();
    let mut reply_buf = [0u8; MAX_DEVICE_REPLY_LEN];
    let Ok(outcome) = device.core.mux.receiver.begin_drive_write(
        cfg,
        1,
        16,
        22,
        &mut device.core.mux.inflater,
        &mut reply_buf,
    ) else {
        panic!("direct start");
    };
    let Ok(start_reply) = device
        .core
        .mux
        .finish_direct_outcome(outcome, &reply_buf, prior, false)
    else {
        panic!("direct finish start");
    };
    assert!(start_reply.begin_frame_pending);
    device.sync_owner_after_core_step(owner, false);
    assert!(etag_cell.load_state() == DisplayedBaselineState::Updating);
    (device, owner, foreign)
}

/// Helper to create a `SharedDevice<16>` with an active `Pipe` upload owned by
/// `owner`, a second connected `foreign`, and a symbolically seeded `SharedCommittedEtag`.
///
/// Uses `begin_drive_pipelined` for setup so CBMC does not symbolically execute
/// `PipeReceiver::handle_frame` (and its `u32 % effective_window` divider) twice.
fn setup_active_pipe(
    etag_cell: &'static SharedCommittedEtag,
    initial_etag: Option<u32>,
) -> (SharedDevice<16>, u32, u32) {
    let Ok(mut device) = SharedDevice::<16>::new(KANI_DISPLAY) else {
        panic!("display config valid");
    };
    let Ok(()) = device.set_pipe_limits(PipeLimits {
        max_window: 4,
        max_ack_every: 2,
        max_frame: 11,
    }) else {
        panic!("pipe limits valid");
    };
    let Ok(owner) = device.connect() else {
        panic!("connect owner");
    };
    let Ok(foreign) = device.connect() else {
        panic!("connect foreign");
    };
    let cfg = od_proto::direct::DriveStartConfig {
        mode: 0,
        refresh: od_proto::direct::DirectRefreshMode::Full,
        flags: wire::DRIVE_WRITE_FLAG_PIPELINED as u8,
        reserved: 0,
        old_etag: None,
        rect: None,
        uncompressed_size: None,
    };
    etag_cell.store(initial_etag);
    device.set_shared_etag(etag_cell);
    let prior = device.baseline_state();
    let mut reply_buf = [0u8; MAX_DEVICE_REPLY_LEN];
    let Ok(outcome) = device.core.mux.pipe_receiver.begin_drive_pipelined(
        cfg,
        1,
        16,
        22,
        &mut device.core.mux.inflater,
        &mut reply_buf,
    ) else {
        panic!("pipe start");
    };
    let Ok(start_reply) = device
        .core
        .mux
        .finish_pipe_outcome(outcome, &reply_buf, prior, false)
    else {
        panic!("pipe finish start");
    };
    assert!(start_reply.begin_frame_pending);
    device.sync_owner_after_core_step(owner, false);
    assert!(etag_cell.load_state() == DisplayedBaselineState::Updating);
    (device, owner, foreign)
}

#[kani::proof]
#[kani::unwind(5)]
fn proof_transfer_mux_direct_rejects_competing_start_and_foreign_gen() {
    static ETAG_CELL: SharedCommittedEtag = SharedCommittedEtag::new();

    let has_etag: bool = kani::any();
    let etag_val: u32 = kani::any();
    let initial_etag = if has_etag { Some(etag_val) } else { None };
    let (mut device, owner, foreign) = setup_active_direct(&ETAG_CELL, initial_etag);

    let inf_active: bool = kani::any();
    let inf_expected: u32 = kani::any();
    device.core.mux.inflater.kani_seed(inf_active, inf_expected);

    let before_active = device.core.mux.active;
    let before_phase = device.core.mux.receiver.phase();
    let before_received = device.core.mux.receiver.received_bytes();
    let before_inflater = device.core.mux.inflater.kani_snapshot();
    let before_owner = device.owner_generation();
    let before_committed = device.core.mux.committed_etag();

    let Ok((reply, _)) =
        device.handle_direct_or_partial_start(foreign, &[0x00, wire::CMD_DIRECT_WRITE_START as u8])
    else {
        panic!("competing direct start");
    };

    assert!(!reply.is_ack());
    assert!(!reply.begin_frame_pending);
    assert!(!reply.abort_pending);
    assert!(device.core.mux.active == before_active);
    assert!(device.core.mux.receiver.phase() == before_phase);
    assert!(device.core.mux.receiver.received_bytes() == before_received);
    assert!(device.core.mux.inflater.kani_snapshot() == before_inflater);
    assert!(device.owner_generation() == before_owner);
    assert!(ETAG_CELL.load_state() == DisplayedBaselineState::Updating);
    assert!(device.core.mux.committed_etag() == before_committed);
    assert!(device.inflater_mut().is_none());
    device.disconnect(owner);

    kani::cover!(true);
}

#[kani::proof]
#[kani::unwind(5)]
fn proof_transfer_mux_direct_rejects_competing_drive_start() {
    static ETAG_CELL: SharedCommittedEtag = SharedCommittedEtag::new();

    let has_etag: bool = kani::any();
    let etag_val: u32 = kani::any();
    let initial_etag = if has_etag { Some(etag_val) } else { None };
    let (mut device, owner, foreign) = setup_active_direct(&ETAG_CELL, initial_etag);

    let inf_active: bool = kani::any();
    let inf_expected: u32 = kani::any();
    device.core.mux.inflater.kani_seed(inf_active, inf_expected);

    let before_active = device.core.mux.active;
    let before_phase = device.core.mux.receiver.phase();
    let before_received = device.core.mux.receiver.received_bytes();
    let before_inflater = device.core.mux.inflater.kani_snapshot();
    let before_owner = device.owner_generation();
    let before_committed = device.core.mux.committed_etag();
    let before_temp = device.core.mux.temperature_c;

    let foreign_temp: i8 = kani::any();
    let Ok((reply, _)) = device.handle_drive_write_start_with_scratch_and_temp(
        foreign,
        &DRIVE_START_FRAME,
        &[],
        foreign_temp,
        None,
    ) else {
        panic!("competing drive start");
    };

    assert!(!reply.is_ack());
    assert!(!reply.begin_frame_pending);
    assert!(!reply.abort_pending);
    assert!(device.core.mux.active == before_active);
    assert!(device.core.mux.receiver.phase() == before_phase);
    assert!(device.core.mux.receiver.received_bytes() == before_received);
    assert!(device.core.mux.inflater.kani_snapshot() == before_inflater);
    assert!(device.core.mux.temperature_c == before_temp);
    assert!(device.owner_generation() == before_owner);
    assert!(ETAG_CELL.load_state() == DisplayedBaselineState::Updating);
    assert!(device.core.mux.committed_etag() == before_committed);
    assert!(device.inflater_mut().is_none());
    device.disconnect(owner);

    kani::cover!(foreign_temp != before_temp);
}

#[kani::proof]
#[kani::unwind(5)]
fn proof_transfer_mux_direct_rejects_cross_protocol_pipe_start() {
    static ETAG_CELL: SharedCommittedEtag = SharedCommittedEtag::new();

    let has_etag: bool = kani::any();
    let etag_val: u32 = kani::any();
    let initial_etag = if has_etag { Some(etag_val) } else { None };
    let (mut device, owner, foreign) = setup_active_direct(&ETAG_CELL, initial_etag);

    let inf_active: bool = kani::any();
    let inf_expected: u32 = kani::any();
    device.core.mux.inflater.kani_seed(inf_active, inf_expected);

    let before_active = device.core.mux.active;
    let before_phase = device.core.mux.receiver.phase();
    let before_received = device.core.mux.receiver.received_bytes();
    let before_inflater = device.core.mux.inflater.kani_snapshot();
    let before_owner = device.owner_generation();
    let before_committed = device.core.mux.committed_etag();

    let Ok(reply) = device.on_request(foreign, &PIPE_START_FRAME) else {
        panic!("direct cross-protocol pipe start");
    };

    assert!(!reply.is_ack());
    assert!(!reply.begin_frame_pending);
    assert!(!reply.abort_pending);
    assert!(device.core.mux.active == before_active);
    assert!(device.core.mux.receiver.phase() == before_phase);
    assert!(device.core.mux.receiver.received_bytes() == before_received);
    assert!(device.core.mux.inflater.kani_snapshot() == before_inflater);
    assert!(device.owner_generation() == before_owner);
    assert!(ETAG_CELL.load_state() == DisplayedBaselineState::Updating);
    assert!(device.core.mux.committed_etag() == before_committed);
    assert!(device.inflater_mut().is_none());
    device.disconnect(owner);

    kani::cover!(true);
}

#[kani::proof]
#[kani::unwind(5)]
fn proof_transfer_mux_direct_rejects_invalid_cmd() {
    static ETAG_CELL: SharedCommittedEtag = SharedCommittedEtag::new();

    let has_etag: bool = kani::any();
    let etag_val: u32 = kani::any();
    let initial_etag = if has_etag { Some(etag_val) } else { None };
    let (mut device, owner, foreign) = setup_active_direct(&ETAG_CELL, initial_etag);

    let inf_active: bool = kani::any();
    let inf_expected: u32 = kani::any();
    device.core.mux.inflater.kani_seed(inf_active, inf_expected);

    let before_active = device.core.mux.active;
    let before_phase = device.core.mux.receiver.phase();
    let before_received = device.core.mux.receiver.received_bytes();
    let before_inflater = device.core.mux.inflater.kani_snapshot();
    let before_owner = device.owner_generation();
    let before_committed = device.core.mux.committed_etag();

    let is_foreign: bool = kani::any();
    let caller = if is_foreign { foreign } else { owner };

    let Ok(reply) = device.on_request(caller, &[0x00, 0xEE]) else {
        panic!("direct invalid opcode");
    };

    assert!(!reply.is_ack());
    assert!(!reply.begin_frame_pending);
    assert!(!reply.abort_pending);
    assert!(device.core.mux.active == before_active);
    assert!(device.core.mux.receiver.phase() == before_phase);
    assert!(device.core.mux.receiver.received_bytes() == before_received);
    assert!(device.core.mux.inflater.kani_snapshot() == before_inflater);
    assert!(device.owner_generation() == before_owner);
    assert!(ETAG_CELL.load_state() == DisplayedBaselineState::Updating);
    assert!(device.core.mux.committed_etag() == before_committed);
    assert!(device.inflater_mut().is_none());
    device.disconnect(owner);

    kani::cover!(!is_foreign);
    kani::cover!(is_foreign);
}

#[kani::proof]
#[kani::unwind(5)]
fn proof_transfer_mux_direct_rejects_oversized_data() {
    static ETAG_CELL: SharedCommittedEtag = SharedCommittedEtag::new();

    let has_etag: bool = kani::any();
    let etag_val: u32 = kani::any();
    let initial_etag = if has_etag { Some(etag_val) } else { None };
    let (mut device, owner, foreign) = setup_active_direct(&ETAG_CELL, initial_etag);

    let inf_active: bool = kani::any();
    let inf_expected: u32 = kani::any();
    device.core.mux.inflater.kani_seed(inf_active, inf_expected);

    let before_active = device.core.mux.active;
    let before_phase = device.core.mux.receiver.phase();
    let before_received = device.core.mux.receiver.received_bytes();
    let before_inflater = device.core.mux.inflater.kani_snapshot();
    let before_owner = device.owner_generation();
    let before_committed = device.core.mux.committed_etag();

    let is_foreign: bool = kani::any();
    let caller = if is_foreign { foreign } else { owner };
    let mut oversized = [0u8; 19];
    oversized[0] = 0x00;
    oversized[1] = wire::CMD_DIRECT_WRITE_DATA as u8;

    let Ok(reply) = device.on_request(caller, &oversized) else {
        panic!("direct oversized data");
    };

    assert!(!reply.is_ack());
    assert!(!reply.begin_frame_pending);
    assert!(!reply.abort_pending);
    assert!(device.core.mux.active == before_active);
    assert!(device.core.mux.receiver.phase() == before_phase);
    assert!(device.core.mux.receiver.received_bytes() == before_received);
    assert!(device.core.mux.inflater.kani_snapshot() == before_inflater);
    assert!(device.owner_generation() == before_owner);
    assert!(ETAG_CELL.load_state() == DisplayedBaselineState::Updating);
    assert!(device.core.mux.committed_etag() == before_committed);
    assert!(device.inflater_mut().is_none());
    device.disconnect(owner);

    kani::cover!(!is_foreign);
    kani::cover!(is_foreign);
}

#[kani::proof]
#[kani::unwind(5)]
fn proof_transfer_mux_pipe_rejects_competing_start_and_foreign_gen() {
    static ETAG_CELL: SharedCommittedEtag = SharedCommittedEtag::new();

    let has_etag: bool = kani::any();
    let etag_val: u32 = kani::any();
    let initial_etag = if has_etag { Some(etag_val) } else { None };
    let (mut device, owner, foreign) = setup_active_pipe(&ETAG_CELL, initial_etag);

    let inf_active: bool = kani::any();
    let inf_expected: u32 = kani::any();
    device.core.mux.inflater.kani_seed(inf_active, inf_expected);

    let before_active = device.core.mux.active;
    let before_phase = device.core.mux.pipe_receiver.phase();
    let before_written = device.core.mux.pipe_receiver.written_bytes();
    let before_expected_seq = device.core.mux.pipe_receiver.expected_seq();
    let before_inflater = device.core.mux.inflater.kani_snapshot();
    let before_owner = device.owner_generation();
    let before_committed = device.core.mux.committed_etag();

    let Ok((reply, _)) =
        device.handle_direct_or_partial_start(foreign, &[0x00, wire::CMD_DIRECT_WRITE_START as u8])
    else {
        panic!("cross-protocol direct start");
    };

    assert!(!reply.is_ack());
    assert!(!reply.begin_frame_pending);
    assert!(!reply.abort_pending);
    assert!(device.core.mux.active == before_active);
    assert!(device.core.mux.pipe_receiver.phase() == before_phase);
    assert!(device.core.mux.pipe_receiver.written_bytes() == before_written);
    assert!(device.core.mux.pipe_receiver.expected_seq() == before_expected_seq);
    assert!(device.core.mux.inflater.kani_snapshot() == before_inflater);
    assert!(device.owner_generation() == before_owner);
    assert!(ETAG_CELL.load_state() == DisplayedBaselineState::Updating);
    assert!(device.core.mux.committed_etag() == before_committed);
    assert!(device.inflater_mut().is_none());
    device.disconnect(owner);

    kani::cover!(true);
}

#[kani::proof]
#[kani::unwind(5)]
fn proof_transfer_mux_pipe_rejects_competing_drive_start() {
    static ETAG_CELL: SharedCommittedEtag = SharedCommittedEtag::new();

    let has_etag: bool = kani::any();
    let etag_val: u32 = kani::any();
    let initial_etag = if has_etag { Some(etag_val) } else { None };
    let (mut device, owner, foreign) = setup_active_pipe(&ETAG_CELL, initial_etag);

    let inf_active: bool = kani::any();
    let inf_expected: u32 = kani::any();
    device.core.mux.inflater.kani_seed(inf_active, inf_expected);

    let before_active = device.core.mux.active;
    let before_phase = device.core.mux.pipe_receiver.phase();
    let before_written = device.core.mux.pipe_receiver.written_bytes();
    let before_expected_seq = device.core.mux.pipe_receiver.expected_seq();
    let before_inflater = device.core.mux.inflater.kani_snapshot();
    let before_owner = device.owner_generation();
    let before_committed = device.core.mux.committed_etag();

    let Ok((reply, _)) = device.handle_drive_write_start(foreign, &DRIVE_START_FRAME, &[]) else {
        panic!("competing drive start");
    };

    assert!(!reply.is_ack());
    assert!(!reply.begin_frame_pending);
    assert!(!reply.abort_pending);
    assert!(device.core.mux.active == before_active);
    assert!(device.core.mux.pipe_receiver.phase() == before_phase);
    assert!(device.core.mux.pipe_receiver.written_bytes() == before_written);
    assert!(device.core.mux.pipe_receiver.expected_seq() == before_expected_seq);
    assert!(device.core.mux.inflater.kani_snapshot() == before_inflater);
    assert!(device.owner_generation() == before_owner);
    assert!(ETAG_CELL.load_state() == DisplayedBaselineState::Updating);
    assert!(device.core.mux.committed_etag() == before_committed);
    assert!(device.inflater_mut().is_none());
    device.disconnect(owner);

    kani::cover!(true);
}

#[kani::proof]
#[kani::unwind(5)]
fn proof_transfer_mux_pipe_rejects_invalid_cmd() {
    static ETAG_CELL: SharedCommittedEtag = SharedCommittedEtag::new();

    let has_etag: bool = kani::any();
    let etag_val: u32 = kani::any();
    let initial_etag = if has_etag { Some(etag_val) } else { None };
    let (mut device, owner, foreign) = setup_active_pipe(&ETAG_CELL, initial_etag);

    let inf_active: bool = kani::any();
    let inf_expected: u32 = kani::any();
    device.core.mux.inflater.kani_seed(inf_active, inf_expected);

    let before_active = device.core.mux.active;
    let before_phase = device.core.mux.pipe_receiver.phase();
    let before_written = device.core.mux.pipe_receiver.written_bytes();
    let before_expected_seq = device.core.mux.pipe_receiver.expected_seq();
    let before_inflater = device.core.mux.inflater.kani_snapshot();
    let before_owner = device.owner_generation();
    let before_committed = device.core.mux.committed_etag();

    let is_foreign: bool = kani::any();
    let caller = if is_foreign { foreign } else { owner };

    let Ok(reply) = device.on_request(caller, &[0x00, 0xEE]) else {
        panic!("pipe invalid opcode");
    };

    assert!(!reply.is_ack());
    assert!(!reply.begin_frame_pending);
    assert!(!reply.abort_pending);
    assert!(device.core.mux.active == before_active);
    assert!(device.core.mux.pipe_receiver.phase() == before_phase);
    assert!(device.core.mux.pipe_receiver.written_bytes() == before_written);
    assert!(device.core.mux.pipe_receiver.expected_seq() == before_expected_seq);
    assert!(device.core.mux.inflater.kani_snapshot() == before_inflater);
    assert!(device.owner_generation() == before_owner);
    assert!(ETAG_CELL.load_state() == DisplayedBaselineState::Updating);
    assert!(device.core.mux.committed_etag() == before_committed);
    assert!(device.inflater_mut().is_none());
    device.disconnect(owner);

    kani::cover!(!is_foreign);
    kani::cover!(is_foreign);
}

#[kani::proof]
#[kani::unwind(5)]
fn proof_transfer_mux_pipe_rejects_competing_pipe_start() {
    static ETAG_CELL: SharedCommittedEtag = SharedCommittedEtag::new();

    let has_etag: bool = kani::any();
    let etag_val: u32 = kani::any();
    let initial_etag = if has_etag { Some(etag_val) } else { None };
    let (mut device, owner, foreign) = setup_active_pipe(&ETAG_CELL, initial_etag);

    let inf_active: bool = kani::any();
    let inf_expected: u32 = kani::any();
    device.core.mux.inflater.kani_seed(inf_active, inf_expected);

    let before_active = device.core.mux.active;
    let before_phase = device.core.mux.pipe_receiver.phase();
    let before_written = device.core.mux.pipe_receiver.written_bytes();
    let before_expected_seq = device.core.mux.pipe_receiver.expected_seq();
    let before_inflater = device.core.mux.inflater.kani_snapshot();
    let before_owner = device.owner_generation();
    let before_committed = device.core.mux.committed_etag();

    let Ok(reply) = device.on_request(foreign, &PIPE_START_FRAME) else {
        panic!("pipe competing start request");
    };

    assert!(!reply.is_ack());
    assert!(!reply.begin_frame_pending);
    assert!(!reply.abort_pending);
    assert!(device.core.mux.active == before_active);
    assert!(device.core.mux.pipe_receiver.phase() == before_phase);
    assert!(device.core.mux.pipe_receiver.written_bytes() == before_written);
    assert!(device.core.mux.pipe_receiver.expected_seq() == before_expected_seq);
    assert!(device.core.mux.inflater.kani_snapshot() == before_inflater);
    assert!(device.owner_generation() == before_owner);
    assert!(ETAG_CELL.load_state() == DisplayedBaselineState::Updating);
    assert!(device.core.mux.committed_etag() == before_committed);
    assert!(device.inflater_mut().is_none());
    device.disconnect(owner);

    kani::cover!(true);
}

#[kani::proof]
#[kani::unwind(5)]
fn proof_transfer_mux_pipe_rejects_oversized_data() {
    static ETAG_CELL: SharedCommittedEtag = SharedCommittedEtag::new();

    let has_etag: bool = kani::any();
    let etag_val: u32 = kani::any();
    let initial_etag = if has_etag { Some(etag_val) } else { None };
    let (mut device, owner, foreign) = setup_active_pipe(&ETAG_CELL, initial_etag);

    let inf_active: bool = kani::any();
    let inf_expected: u32 = kani::any();
    device.core.mux.inflater.kani_seed(inf_active, inf_expected);

    let before_active = device.core.mux.active;
    let before_phase = device.core.mux.pipe_receiver.phase();
    let before_written = device.core.mux.pipe_receiver.written_bytes();
    let before_expected_seq = device.core.mux.pipe_receiver.expected_seq();
    let before_inflater = device.core.mux.inflater.kani_snapshot();
    let before_owner = device.owner_generation();
    let before_committed = device.core.mux.committed_etag();

    let is_foreign: bool = kani::any();
    let caller = if is_foreign { foreign } else { owner };
    // Default BLE max_frame is PIPE_MAX_FRAME (244) -> payload_cap = 241.
    // Set tight pipe limits in setup or send 245 bytes (payload_len = 242 > 241)?
    // Even better: set_pipe_limits(max_frame=11 -> payload_cap=8) before start!
    let mut oversized = [0u8; 12];
    oversized[0] = 0x00;
    oversized[1] = wire::CMD_PIPE_WRITE_DATA as u8;
    oversized[2] = 0; // seq = 0, 9 bytes payload > payload_cap = 8

    let Ok(reply) = device.on_request(caller, &oversized) else {
        panic!("pipe oversized data request");
    };

    assert!(!reply.is_ack());
    assert!(!reply.begin_frame_pending);
    assert!(!reply.abort_pending);
    assert!(device.core.mux.active == before_active);
    assert!(device.core.mux.pipe_receiver.phase() == before_phase);
    assert!(device.core.mux.pipe_receiver.written_bytes() == before_written);
    assert!(device.core.mux.pipe_receiver.expected_seq() == before_expected_seq);
    assert!(device.core.mux.inflater.kani_snapshot() == before_inflater);
    assert!(device.owner_generation() == before_owner);
    assert!(ETAG_CELL.load_state() == DisplayedBaselineState::Updating);
    assert!(device.core.mux.committed_etag() == before_committed);
    assert!(device.inflater_mut().is_none());
    device.disconnect(owner);

    kani::cover!(!is_foreign);
    kani::cover!(is_foreign);
}

#[kani::proof]
#[kani::unwind(5)]
fn proof_transfer_mux_direct_release_on_disconnect_abort_or_expiry_preserves_etag() {
    static ETAG_CELL: SharedCommittedEtag = SharedCommittedEtag::new();

    let has_etag: bool = kani::any();
    let etag_val: u32 = kani::any();
    let initial_etag = if has_etag { Some(etag_val) } else { None };
    let (mut device, owner, other) = setup_active_direct(&ETAG_CELL, initial_etag);

    device.core.mux.inflater.kani_seed(true, 16);

    // Non-owner cannot abort or expire the owner's active transfer.
    assert!(!device.abort_upload(other));
    assert!(!device.expire_inactive_upload(other));
    assert!(device.owner_generation() == Some(TransferGen::new(owner)));
    assert!(device.core.mux.active == ActiveProtocol::Direct);

    let action: u8 = kani::any();
    kani::assume(action <= 2);

    let released = match action {
        0 => device.disconnect(owner),
        1 => device.abort_upload(owner),
        _ => device.expire_inactive_upload(owner),
    };
    assert!(released);
    assert!(device.owner_generation().is_none());
    assert!(device.core.mux.active == ActiveProtocol::Idle);
    assert!(device.core.mux.receiver.phase() == DirectReceivePhase::Idle);
    {
        let snap = device.core.mux.inflater.kani_snapshot();
        assert!(!snap.active);
        assert!(snap.expected == 0);
        assert!(snap.reset_count == 1);
    }
    assert!(device.inflater_mut().is_some());
    // `OD-203` `R02`: abort, expiry, or disconnect after admitted START transitions
    // BOTH local and shared baseline to `Unknown` — stale ETag can NEVER resurrect.
    assert!(ETAG_CELL.load_state() == DisplayedBaselineState::Unknown);
    assert!(ETAG_CELL.load().is_none());
    assert!(device.baseline_state() == DisplayedBaselineState::Unknown);
    assert!(device.core.mux.committed_etag().is_none());
    device.sync_etag_from_shared();
    assert!(device.baseline_state() == DisplayedBaselineState::Unknown);

    if action == 0 {
        assert!(!device.is_connected(owner));
        assert!(device.complete_refresh(owner, true) == Err(DeviceError::RetiredConnection));
    }

    kani::cover!(action == 0);
    kani::cover!(action == 1);
    kani::cover!(action == 2);
}

#[kani::proof]
#[kani::unwind(5)]
fn proof_transfer_mux_pipe_release_on_disconnect_abort_or_expiry_invalidates_baseline() {
    static ETAG_CELL: SharedCommittedEtag = SharedCommittedEtag::new();

    let has_etag: bool = kani::any();
    let etag_val: u32 = kani::any();
    let initial_etag = if has_etag { Some(etag_val) } else { None };
    let (mut device, owner, other) = setup_active_pipe(&ETAG_CELL, initial_etag);

    device.core.mux.inflater.kani_seed(true, 16);

    // Non-owner cannot abort or expire the owner's active transfer.
    assert!(!device.abort_upload(other));
    assert!(!device.expire_inactive_upload(other));
    assert!(device.owner_generation() == Some(TransferGen::new(owner)));
    assert!(device.core.mux.active == ActiveProtocol::Pipe);

    let action: u8 = kani::any();
    kani::assume(action <= 2);

    let released = match action {
        0 => device.disconnect(owner),
        1 => device.abort_upload(owner),
        _ => device.expire_inactive_upload(owner),
    };
    assert!(released);
    assert!(device.owner_generation().is_none());
    assert!(device.core.mux.active == ActiveProtocol::Idle);
    assert!(device.core.mux.pipe_receiver.phase() == PipeReceivePhase::Idle);
    {
        let snap = device.core.mux.inflater.kani_snapshot();
        assert!(!snap.active);
        assert!(snap.expected == 0);
        assert!(snap.reset_count == 1);
    }
    assert!(device.inflater_mut().is_some());
    assert!(ETAG_CELL.load_state() == DisplayedBaselineState::Unknown);
    assert!(ETAG_CELL.load().is_none());
    assert!(device.baseline_state() == DisplayedBaselineState::Unknown);
    assert!(device.core.mux.committed_etag().is_none());
    device.sync_etag_from_shared();
    assert!(device.baseline_state() == DisplayedBaselineState::Unknown);

    if action == 0 {
        assert!(!device.is_connected(owner));
        assert!(device.complete_refresh(owner, true) == Err(DeviceError::RetiredConnection));
    }

    kani::cover!(action == 0);
    kani::cover!(action == 1);
    kani::cover!(action == 2);
}

const KANI_TINY_DISPLAY: DisplayConfiguration = DisplayConfiguration {
    width: 8,
    height: 1,
    color_scheme: wire::ColorScheme::Mono as u8,
    supports_partial: false,
};

fn enter_receiving_tiny_direct(device: &mut SharedDevice<1>, owner: u32) {
    let prior = device.baseline_state();
    device.core.mux.active = ActiveProtocol::Direct;
    device.core.mux.receiver.kani_enter_receiving();
    device.core.mux.mark_active_updating(prior);
    device.sync_owner_after_core_step(owner, false);
}

fn setup_active_direct_tiny(
    etag_cell: &'static SharedCommittedEtag,
    initial_etag: Option<u32>,
) -> (SharedDevice<1>, u32, u32) {
    let Ok(mut device) = SharedDevice::<1>::new(KANI_TINY_DISPLAY) else {
        panic!("tiny display config valid");
    };
    let Ok(owner) = device.connect() else {
        panic!("connect owner");
    };
    let Ok(foreign) = device.connect() else {
        panic!("connect foreign");
    };
    etag_cell.store(initial_etag);
    device.set_shared_etag(etag_cell);
    enter_receiving_tiny_direct(&mut device, owner);
    assert!(etag_cell.load_state() == DisplayedBaselineState::Updating);
    (device, owner, foreign)
}

fn enter_refreshing_tiny_direct(
    device: &mut SharedDevice<1>,
    owner: u32,
    pending_etag: Option<u32>,
) {
    let prior = device.baseline_state();
    device.core.mux.active = ActiveProtocol::Direct;
    device.core.mux.receiver.kani_enter_refreshing(pending_etag);
    device.core.mux.mark_active_updating(prior);
    device.sync_owner_after_core_step(owner, false);
}

fn setup_refreshing_direct_tiny(
    etag_cell: &'static SharedCommittedEtag,
    initial_etag: Option<u32>,
    pending_etag: Option<u32>,
) -> (SharedDevice<1>, u32, u32) {
    let Ok(mut device) = SharedDevice::<1>::new(KANI_TINY_DISPLAY) else {
        panic!("tiny display config valid");
    };
    let Ok(owner) = device.connect() else {
        panic!("connect owner");
    };
    let Ok(foreign) = device.connect() else {
        panic!("connect foreign");
    };
    etag_cell.store(initial_etag);
    device.set_shared_etag(etag_cell);
    enter_refreshing_tiny_direct(&mut device, owner, pending_etag);
    assert!(etag_cell.load_state() == DisplayedBaselineState::Updating);
    assert!(device.core.mux.is_refreshing());
    (device, owner, foreign)
}

#[kani::proof]
#[kani::unwind(3)]
fn proof_refresh_ticket_attempt_fence() {
    static ETAG_CELL: SharedCommittedEtag = SharedCommittedEtag::new();

    let (mut device, owner, _other) =
        setup_refreshing_direct_tiny(&ETAG_CELL, Some(0x1111_2222), None);
    let Some(ticket1) = device.take_refresh_ticket(owner) else {
        panic!("ticket1 must mint");
    };
    assert!(device.take_refresh_ticket(owner).is_none());

    // Abort transfer 1 and enter Refreshing for transfer 2 on the SAME connection generation!
    assert!(device.abort_upload(owner));
    enter_refreshing_tiny_direct(&mut device, owner, Some(0x2222_3333));

    let outcome_choice: u8 = kani::any();
    kani::assume(outcome_choice <= 2);
    let stale_outcome = match outcome_choice {
        0 => RefreshOutcome::Completed,
        1 => RefreshOutcome::RejectedBeforePanelMutation,
        _ => RefreshOutcome::FailedAfterPanelMutation,
    };
    assert!(
        device.complete_refresh_with_ticket(ticket1, stale_outcome)
            == Err(DeviceError::InvalidRequest)
    );
    assert!(device.is_upload_active());
    assert!(device.core.mux.is_refreshing());

    let Some(ticket2) = device.take_refresh_ticket(owner) else {
        panic!("ticket2 must mint");
    };
    let Ok(done) = device.complete_refresh_with_ticket(ticket2, RefreshOutcome::Completed) else {
        panic!("ticket2 must complete");
    };
    assert!(done.image_complete);
    assert!(ETAG_CELL.load() == Some(0x2222_3333));
    kani::cover!(outcome_choice == 0);
    kani::cover!(outcome_choice == 1);
    kani::cover!(outcome_choice == 2);
}

#[kani::proof]
#[kani::unwind(3)]
fn proof_same_owner_start_replaces_receiving_vs_refreshing() {
    static ETAG_CELL: SharedCommittedEtag = SharedCommittedEtag::new();

    let (mut device, owner, foreign) = setup_active_direct_tiny(&ETAG_CELL, Some(0x1111_2222));
    let is_foreign: bool = kani::any();

    let before_transfer_gen = device
        .owner_lease
        .as_ref()
        .map(|l| l.transfer_gen)
        .unwrap_or(TransferGen::new(0));
    let before_phase = device.core.mux.receiver.phase();
    let caller = if is_foreign { foreign } else { owner };

    let Ok(reply) = device.on_request(caller, &[0x00, wire::CMD_DIRECT_WRITE_START as u8]) else {
        panic!("start request");
    };
    if is_foreign {
        assert!(!reply.is_ack());
        assert!(!reply.abort_pending);
        assert!(!reply.begin_frame_pending);
        assert!(device.core.mux.receiver.phase() == before_phase);
        assert!(device.owner_lease.as_ref().map(|l| l.transfer_gen) == Some(before_transfer_gen));
        kani::cover!(true);
    } else {
        // Same-owner Receiving replacement: aborts prior, starts fresh, bumps transfer_gen!
        assert!(reply.is_ack());
        assert!(reply.abort_pending);
        assert!(reply.begin_frame_pending);
        assert!(device.core.mux.receiver.phase() == DirectReceivePhase::Receiving);
        assert!(device.owner_lease.as_ref().map(|l| l.transfer_gen) != Some(before_transfer_gen));
        kani::cover!(true);
    }
    device.disconnect(owner);
}

#[kani::proof]
#[kani::unwind(3)]
fn proof_start_rejected_while_refreshing() {
    static ETAG_CELL: SharedCommittedEtag = SharedCommittedEtag::new();

    let (mut device, owner, foreign) =
        setup_refreshing_direct_tiny(&ETAG_CELL, Some(0x1111_2222), None);

    let is_foreign: bool = kani::any();
    let before_transfer_gen = device
        .owner_lease
        .as_ref()
        .map(|l| l.transfer_gen)
        .unwrap_or(TransferGen::new(0));
    let caller = if is_foreign { foreign } else { owner };

    let Ok(reply) = device.on_request(caller, &[0x00, wire::CMD_DIRECT_WRITE_START as u8]) else {
        panic!("start request");
    };
    assert!(!reply.is_ack());
    assert!(!reply.abort_pending);
    assert!(!reply.begin_frame_pending);
    assert!(device.core.mux.receiver.phase() == DirectReceivePhase::Refreshing);
    assert!(device.owner_lease.as_ref().map(|l| l.transfer_gen) == Some(before_transfer_gen));
    kani::cover!(is_foreign);
    kani::cover!(!is_foreign);
    device.disconnect(owner);
}

#[kani::proof]
#[kani::unwind(3)]
fn proof_malformed_drive_start_preserves_active() {
    static ETAG_CELL: SharedCommittedEtag = SharedCommittedEtag::new();

    let in_refreshing: bool = kani::any();
    let is_foreign: bool = kani::any();
    let (mut device, owner, foreign) = if in_refreshing {
        setup_refreshing_direct_tiny(&ETAG_CELL, Some(0x1111_2222), None)
    } else {
        setup_active_direct_tiny(&ETAG_CELL, Some(0x1111_2222))
    };

    let before_transfer_gen = device
        .owner_lease
        .as_ref()
        .map(|l| l.transfer_gen)
        .unwrap_or(TransferGen::new(0));
    let before_phase = device.core.mux.receiver.phase();
    let caller = if is_foreign { foreign } else { owner };

    // Reserved flag bit 0x20 on 0x0085 must NEVER disturb an active transfer.
    let bad_drive = [0x00u8, 0x85, 0x01, 0x00, 0x20, 0x00, 0x00];
    let Ok((reply, _)) = device.handle_drive_write_start(caller, &bad_drive, &[]) else {
        panic!("malformed drive start");
    };
    assert!(!reply.is_ack());
    assert!(!reply.abort_pending);
    assert!(device.core.mux.receiver.phase() == before_phase);
    assert!(device.owner_lease.as_ref().map(|l| l.transfer_gen) == Some(before_transfer_gen));
    kani::cover!(in_refreshing && is_foreign);
    kani::cover!(in_refreshing && !is_foreign);
    kani::cover!(!in_refreshing && is_foreign);
    kani::cover!(!in_refreshing && !is_foreign);
    device.disconnect(owner);
}
