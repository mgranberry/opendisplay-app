//! Independent external golden vectors for `OD-203` device-side invariants:
//! `R02` (`G17`, `G18`), `R03` (`G05`, `G06`, `G07`), `R07` (`G12`), `R08` (`G11`),
//! `R09`/`R10` (`G01`, `G02`, `G08`, `G09`, `G10`), `R11` (same-owner replacement vs
//! foreign/refreshing busy), `R13` (`G20`), and `R14` (`G21` + drop-bomb).
//!
//! Expected wire bytes are pinned as independent hex literals.

use core::future::Future;
use core::num::NonZeroU32;
use core::pin::pin;
use core::task::{Context, Poll, Waker};

use od_device::{
    DisplayConfiguration, DisplaySink, RefreshMode, RefreshOutcome, SharedCommittedEtag,
    SharedDevice,
};
use od_proto::config::encode_config;
use od_proto::direct::{
    DirectRefreshMode, DirectTransfer, DisplayedBaselineState, DriveStartConfig,
};
use od_proto::drive_modes::PartialRect;
use od_proto::generated::tlv_schema::DisplayConfig;
use od_proto::generated::wire_constants as wire;

fn block_on<F: Future>(fut: F) -> F::Output {
    let mut fut = pin!(fut);
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    match fut.as_mut().poll(&mut cx) {
        Poll::Ready(v) => v,
        Poll::Pending => panic!("unexpected Pending"),
    }
}

/// Recording display sink verifying exact side-effect counts (temperature, mode,
/// begin_frame, write_chunk, abort, refresh).
#[derive(Default)]
struct RecordingSink {
    temp_calls: Vec<i8>,
    mode_calls: Vec<Option<u8>>,
    skip_old_calls: Vec<bool>,
    begin_calls: usize,
    write_bytes: usize,
    abort_calls: usize,
    refresh_calls: usize,
}

impl DisplaySink for RecordingSink {
    type Error = ();

    fn set_temperature_c(&mut self, temp_c: i8) {
        self.temp_calls.push(temp_c);
    }

    fn select_drive_mode(&mut self, mode: Option<u8>) {
        self.mode_calls.push(mode);
    }

    fn set_skip_old_plane(&mut self, skip: bool) {
        self.skip_old_calls.push(skip);
    }

    async fn begin_frame(
        &mut self,
        _display: DisplayConfiguration,
        _partial_rect: Option<PartialRect>,
    ) -> Result<(), Self::Error> {
        self.begin_calls += 1;
        Ok(())
    }

    async fn write_chunk(&mut self, _offset: usize, chunk: &[u8]) -> Result<(), Self::Error> {
        self.write_bytes += chunk.len();
        Ok(())
    }

    async fn refresh(&mut self, _mode: RefreshMode) -> Result<(), Self::Error> {
        self.refresh_calls += 1;
        Ok(())
    }

    async fn abort(&mut self) {
        self.abort_calls += 1;
    }
}

fn build_test_flex_blob() -> ([u8; 1024], usize) {
    let mut disp = DisplayConfig::zeroed();
    disp.set_pixel_width(64);
    disp.set_pixel_height(32);
    disp.set_color_scheme(wire::ColorScheme::Mono as u8);
    disp.set_partial_update_support(wire::PartialUpdateSupport::Supported as u8);

    let mut pkts = [0u8; 1024];
    let mut pos = 0usize;

    // 0x20 DisplayConfig
    pkts[pos] = 0;
    pkts[pos + 1] = DisplayConfig::<()>::ID;
    pkts[pos + 2..pos + 2 + disp.as_bytes().len()].copy_from_slice(disp.as_bytes());
    pos += 2 + disp.as_bytes().len();

    // Mode 0: Full-only (no WINDOW/RECT support), 1 pass, 1 plane
    {
        let seq: &[u8] = &[0x00, 0x03]; // OD_SEQ_ESC_IMAGE
        let body_len = 37 + seq.len();
        pkts[pos] = 0;
        pkts[pos + 1] = 0xAE;
        pkts[pos + 2..pos + 4].copy_from_slice(&(body_len as u16).to_le_bytes());
        let body = &mut pkts[pos + 4..pos + 4 + body_len];
        body.fill(0);
        body[0] = 0; // instance_number
        body[1] = 0; // mode_index = 0
        body[14] = 0xFF;
        body[15] = 1; // passes
        body[19..27].fill(0xFF);
        body[35..37].copy_from_slice(&(seq.len() as u16).to_le_bytes());
        body[37..37 + seq.len()].copy_from_slice(seq);
        pos += 4 + body_len;
    }

    // Mode 1: FAST sequence supporting RECT + requiring OLD and NEW planes (2 planes)
    {
        // OD_SEQ_ESC_WINDOW (0x00, 0x0C, 1 pair: kind=0, val=0) +
        // 2x OD_SEQ_ESC_IMAGE (0x00, 0x03) -> has_window = true, image_count = 2 (OLD + NEW)
        let seq: &[u8] = &[
            0x00, 0x0C, 0x01, 0x00, 0x00, // Window (1 literal pair)
            0x00, 0x03, // Image (OLD plane)
            0x00, 0x03, // Image (NEW plane)
        ];
        let ext_len = 8usize;
        let body_len = 37 + seq.len() + ext_len;
        pkts[pos] = 1;
        pkts[pos + 1] = 0xAE;
        pkts[pos + 2..pos + 4].copy_from_slice(&(body_len as u16).to_le_bytes());
        let body = &mut pkts[pos + 4..pos + 4 + body_len];
        body.fill(0);
        body[0] = 0; // instance_number
        body[1] = 1; // mode_index = 1
        body[14] = 0xFF;
        body[15] = 1; // passes
        body[19..27].fill(0xFF);
        body[35..37].copy_from_slice(&(seq.len() as u16).to_le_bytes());
        body[37..37 + seq.len()].copy_from_slice(seq);
        let ext = &mut body[37 + seq.len()..];
        ext[0] = wire::OD_DRIVE_MODE_EXT_VERSION as u8;
        ext[wire::OD_DRIVE_MODE_EXT_OFF_FLAGS as usize] =
            (wire::OD_DRIVE_MODE_FLAG_AREA | wire::OD_DRIVE_MODE_FLAG_FAST) as u8;
        ext[wire::OD_DRIVE_MODE_EXT_OFF_ALIGN as usize] = 8;
        pos += 4 + body_len;
    }

    let mut blob = [0u8; 1024];
    let len = encode_config(&pkts[..pos], &mut blob).unwrap();
    (blob, len)
}

fn establish_baseline<const CAP: usize>(
    dev: &mut SharedDevice<CAP>,
    conn: u32,
    etag: u32,
    frame_bytes: usize,
) {
    let r = dev.on_request(conn, &[0x00, 0x70]).unwrap();
    assert_eq!(r.response(), &[0x00, 0x70]);
    let mut data = vec![0u8; 2 + frame_bytes];
    data[1] = 0x71;
    dev.on_request(conn, &data).unwrap();
    let mut end = [0x00, 0x72, 0x00, 0, 0, 0, 0];
    end[3..7].copy_from_slice(&etag.to_be_bytes());
    let er = dev.on_request(conn, &end).unwrap();
    assert!(er.refresh_pending);
    let ticket = dev.take_refresh_ticket(conn).unwrap();
    let done = dev
        .complete_refresh_with_ticket(ticket, RefreshOutcome::Completed)
        .unwrap();
    assert!(done.image_complete);
    assert_eq!(
        dev.baseline_state(),
        DisplayedBaselineState::Known(NonZeroU32::new(etag).unwrap())
    );
}

#[test]
fn g01_to_g12_device_admission_exact_wire_nacks_and_zero_side_effects() {
    let (blob, blob_len) = build_test_flex_blob();
    let display = DisplayConfiguration {
        width: 64,
        height: 32,
        color_scheme: 0,
        supports_partial: true,
    };
    let mut dev = SharedDevice::<512>::new(display).unwrap();
    let conn = dev.connect().unwrap();
    establish_baseline(&mut dev, conn, 0x1122_3344, 256);

    let mut scratch = [0u8; 1024];
    let mut chunk_buf = [0u8; 64];
    let mut sink = RecordingSink::default();

    // Helper: dispatch 0x0085 through SharedDevice::dispatch_upload_start_with_sink
    let mut run_drive = |req: &[u8]| -> Vec<u8> {
        let out = block_on(dev.dispatch_upload_start_with_sink(
            conn,
            req,
            &blob[..blob_len],
            22,
            display,
            false,
            &mut scratch,
            &mut chunk_buf,
            &mut sink,
        ))
        .unwrap()
        .unwrap();
        assert!(!out.reply.begin_frame_pending);
        out.reply.response().to_vec()
    };

    // G01: flags = 0x20, mode = 1 -> FF 85 01 01
    assert_eq!(
        run_drive(&[0x00, 0x85, 0x01, 0x00, 0x20, 0x00, 0x00]),
        vec![0xFF, 0x85, 0x01, 0x01]
    );
    // G02: flags = 0x80, mode = 1 -> FF 85 01 01
    assert_eq!(
        run_drive(&[0x00, 0x85, 0x01, 0x00, 0x80, 0x00, 0x00]),
        vec![0xFF, 0x85, 0x01, 0x01]
    );
    // G03: nonzero reserved without INLINE_LUT -> FF 85 01 01
    assert_eq!(
        run_drive(&[0x00, 0x85, 0x01, 0x00, 0x00, 0x01, 0x00]),
        vec![0xFF, 0x85, 0x01, 0x01]
    );
    // G04: INLINE_LUT (0x04) with reserved == 0 -> FF 85 01 01
    assert_eq!(
        run_drive(&[0x00, 0x85, 0x01, 0x00, 0x04, 0x00, 0x00]),
        vec![0xFF, 0x85, 0x01, 0x01]
    );
    // G05: RECT (0x10) without ETAG -> FF 85 01 01
    assert_eq!(
        run_drive(&[0x00, 0x85, 0x01, 0x01, 0x10, 0x00, 0x00, 0, 0, 0, 0, 16, 0, 8, 0]),
        vec![0xFF, 0x85, 0x01, 0x01]
    );
    // G06: RECT + ETAG (0x18) with ETAG == 0 -> FF 85 01 01
    assert_eq!(
        run_drive(&[0x00, 0x85, 0x01, 0x01, 0x18, 0x00, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 16, 0, 8, 0]),
        vec![0xFF, 0x85, 0x01, 0x01]
    );
    // G07: RECT + ETAG (0x18) with stale nonzero ETAG -> FF 85 09 01
    assert_eq!(
        run_drive(&[
            0x00, 0x85, 0x01, 0x01, 0x18, 0x00, 0x00, 0xDE, 0xAD, 0xBE, 0xEF, 0, 0, 0, 0, 16, 0, 8,
            0
        ]),
        vec![0xFF, 0x85, 0x09, 0x01]
    );
    // G08: Matching claim, unaligned x = 3 -> FF 85 01 01 (BAD_ARGS, R09)
    assert_eq!(
        run_drive(&[
            0x00, 0x85, 0x01, 0x01, 0x18, 0x00, 0x00, 0x11, 0x22, 0x33, 0x44, 3, 0, 0, 0, 16, 0, 8,
            0
        ]),
        vec![0xFF, 0x85, 0x01, 0x01]
    );
    // G09: Matching claim, OOB x = 56, w = 16 (> 64) -> FF 85 01 01 (BAD_ARGS, R09)
    assert_eq!(
        run_drive(&[
            0x00, 0x85, 0x01, 0x01, 0x18, 0x00, 0x00, 0x11, 0x22, 0x33, 0x44, 56, 0, 0, 0, 16, 0,
            8, 0
        ]),
        vec![0xFF, 0x85, 0x01, 0x01]
    );
    // G10: Matching claim, mode 0 lacks RECT support -> FF 85 05 00 (UNSUPPORTED, R09)
    assert_eq!(
        run_drive(&[
            0x00, 0x85, 0x00, 0x01, 0x18, 0x00, 0x00, 0x11, 0x22, 0x33, 0x44, 0, 0, 0, 0, 16, 0, 8,
            0
        ]),
        vec![0xFF, 0x85, 0x05, 0x00]
    );
    // G11: RECT + PIPELINED (0x1A) with matching claim -> FF 85 05 01 (UNSUPPORTED, R08)
    assert_eq!(
        run_drive(&[
            0x00, 0x85, 0x01, 0x01, 0x1A, 0x00, 0x00, 0x11, 0x22, 0x33, 0x44, 0, 0, 0, 0, 16, 0, 8,
            0
        ]),
        vec![0xFF, 0x85, 0x05, 0x01]
    );
    // G12 (R07): Compressed FAST sequence RECT (16x8 Mono -> 16 B per plane, 32 B OLD+NEW)
    // declaring 16 B (1 plane) must be rejected (BAD_SIZE or UNSUPPORTED when compression off),
    // NEVER silently accepted with skip_old_plane = true!
    let g12_reply = run_drive(&[
        0x00, 0x85, 0x01, 0x01, 0x19, 0x00, 0x00, // COMPRESSED | ETAG | RECT
        0x11, 0x22, 0x33, 0x44, // matching ETAG
        0, 0, 0, 0, 16, 0, 8, 0, // rect 16x8
        16, 0, 0, 0, // uncompressed_size = 16 (1 plane instead of 32 B 2 planes!)
    ]);
    #[cfg(feature = "bounded-inflate")]
    assert_eq!(g12_reply, vec![0xFF, 0x85, 0x04, 0x01]);
    #[cfg(not(feature = "bounded-inflate"))]
    assert_eq!(g12_reply, vec![0xFF, 0x85, 0x05, 0x01]);

    // Every single preflight NACK above must leave sink untouched and baseline Known!
    assert!(
        sink.temp_calls.is_empty(),
        "rejected START must never call sink.set_temperature_c (R13)"
    );
    assert!(sink.mode_calls.is_empty());
    assert_eq!(sink.begin_calls, 0);
    assert_eq!(sink.write_bytes, 0);
    assert_eq!(
        dev.baseline_state(),
        DisplayedBaselineState::Known(NonZeroU32::new(0x1122_3344).unwrap())
    );
}

#[test]
fn g20_foreign_start_rejected_with_zero_sink_or_temperature_mutation() {
    let (blob, blob_len) = build_test_flex_blob();
    let display = DisplayConfiguration {
        width: 64,
        height: 32,
        color_scheme: 0,
        supports_partial: true,
    };
    let mut dev = SharedDevice::<512>::new(display).unwrap();
    let owner = dev.connect().unwrap();
    let foreign = dev.connect().unwrap();

    let mut scratch = [0u8; 1024];
    let mut chunk_buf = [0u8; 64];
    let mut sink = RecordingSink::default();

    // Owner starts a valid mode-0 drive upload at 22°C.
    let mut tx = DirectTransfer::new();
    let mut req = [0u8; 32];
    let n = tx
        .start_drive(
            DriveStartConfig {
                mode: 0,
                refresh: DirectRefreshMode::Full,
                flags: 0,
                reserved: 0,
                old_etag: None,
                rect: None,
                uncompressed_size: None,
            },
            &[],
            &mut req,
        )
        .unwrap();
    let out1 = block_on(dev.dispatch_upload_start_with_sink(
        owner,
        &req[..n],
        &blob[..blob_len],
        22,
        display,
        false,
        &mut scratch,
        &mut chunk_buf,
        &mut sink,
    ))
    .unwrap()
    .unwrap();
    assert!(out1.reply.begin_frame_pending);
    assert_eq!(sink.temp_calls, vec![22]);
    assert_eq!(sink.begin_calls, 1);

    // Foreign connection sends a valid START with a different temperature (-5°C).
    // Must be rejected with FF 85 08 00 (PANEL_BUSY) and ZERO sink/temperature mutation!
    let out2 = block_on(dev.dispatch_upload_start_with_sink(
        foreign,
        &req[..n],
        &blob[..blob_len],
        -5,
        display,
        false,
        &mut scratch,
        &mut chunk_buf,
        &mut sink,
    ))
    .unwrap()
    .unwrap();
    assert_eq!(out2.reply.response(), &[0xFF, 0x85, 0x08, 0x00]);
    assert_eq!(
        sink.temp_calls,
        vec![22],
        "foreign START must NEVER mutate sink temperature (R13 / G20)"
    );
    assert_eq!(sink.begin_calls, 1);
    assert_eq!(sink.abort_calls, 0);
}

#[test]
fn g17_g18_shared_baseline_no_resurrection_across_failure_abort_and_disconnect() {
    static SHARED: SharedCommittedEtag = SharedCommittedEtag::new();
    SHARED.store_state(DisplayedBaselineState::Unknown);

    let display = DisplayConfiguration {
        width: 16,
        height: 8,
        color_scheme: 0,
        supports_partial: true,
    };
    let mut dev_a = SharedDevice::<16>::new(display)
        .unwrap()
        .with_shared_etag(&SHARED);
    let mut dev_b = SharedDevice::<16>::new(display)
        .unwrap()
        .with_shared_etag(&SHARED);

    let conn_a = dev_a.connect().unwrap();
    let conn_b = dev_b.connect().unwrap();

    // Establish Known(0xAAAA_BBBB) on dev_a -> visible on SHARED.
    establish_baseline(&mut dev_a, conn_a, 0xAAAA_BBBB, 16);
    assert_eq!(
        SHARED.load_state(),
        DisplayedBaselineState::Known(NonZeroU32::new(0xAAAA_BBBB).unwrap())
    );

    // Admitting START on dev_a immediately transitions BOTH dev_a and SHARED to Updating!
    assert!(dev_a.on_request(conn_a, &[0x00, 0x70]).unwrap().is_ack());
    assert_eq!(dev_a.baseline_state(), DisplayedBaselineState::Updating);
    assert_eq!(SHARED.load_state(), DisplayedBaselineState::Updating);

    // Disconnect dev_a mid-transfer -> transitions BOTH dev_a and SHARED to Unknown!
    assert!(dev_a.disconnect(conn_a));
    assert_eq!(dev_a.baseline_state(), DisplayedBaselineState::Unknown);
    assert_eq!(SHARED.load_state(), DisplayedBaselineState::Unknown);

    // Sibling dev_b cannot resurrect 0xAAAA_BBBB!
    let mut partial_req = [0u8; 19];
    partial_req[0] = 0x00;
    partial_req[1] = wire::CMD_PARTIAL_WRITE_START as u8;
    partial_req[3..7].copy_from_slice(&0xAAAA_BBBBu32.to_be_bytes());
    partial_req[7..11].copy_from_slice(&0xCCCC_DDDDu32.to_be_bytes());
    partial_req[15..17].copy_from_slice(&8u16.to_be_bytes());
    partial_req[17..19].copy_from_slice(&8u16.to_be_bytes());
    let rej = dev_b.on_request(conn_b, &partial_req).unwrap();
    assert_eq!(rej.response(), &[0xFF, 0x76, 0x01]);
}

#[test]
fn g21_refresh_ticket_fences_late_completion_and_supports_typed_outcomes() {
    let display = DisplayConfiguration {
        width: 16,
        height: 8,
        color_scheme: 0,
        supports_partial: false,
    };
    let mut dev = SharedDevice::<16>::new(display).unwrap();
    let conn = dev.connect().unwrap();
    establish_baseline(&mut dev, conn, 0x1111_2222, 16);

    // Transfer 1 enters Refreshing and mints ticket1.
    dev.on_request(conn, &[0x00, 0x70]).unwrap();
    let mut data = [0u8; 18];
    data[1] = 0x71;
    dev.on_request(conn, &data).unwrap();
    dev.on_request(conn, &[0x00, 0x72, 0x00, 0x33, 0x33, 0x44, 0x44])
        .unwrap();
    let ticket1 = dev.take_refresh_ticket(conn).unwrap();
    // Second call for same attempt returns None.
    assert!(dev.take_refresh_ticket(conn).is_none());

    // Abort transfer 1 and start transfer 2 on the SAME connection generation.
    assert!(dev.abort_upload(conn));
    dev.on_request(conn, &[0x00, 0x70]).unwrap();
    dev.on_request(conn, &data).unwrap();
    dev.on_request(conn, &[0x00, 0x72, 0x00, 0x55, 0x55, 0x66, 0x66])
        .unwrap();

    // Late completion for transfer 1 MUST be rejected without disturbing transfer 2 (`G21`).
    assert!(dev
        .complete_refresh_with_ticket(ticket1, RefreshOutcome::Completed)
        .is_err());
    assert!(dev.is_upload_active());

    // Transfer 2 completes cleanly via its own ticket.
    let ticket2 = dev.take_refresh_ticket(conn).unwrap();
    let done = dev
        .complete_refresh_with_ticket(ticket2, RefreshOutcome::Completed)
        .unwrap();
    assert!(done.image_complete);
    assert_eq!(
        dev.baseline_state(),
        DisplayedBaselineState::Known(NonZeroU32::new(0x5555_6666).unwrap())
    );

    // Transfer 3 reports RejectedBeforePanelMutation -> restores 0x5555_6666!
    dev.on_request(conn, &[0x00, 0x70]).unwrap();
    assert_eq!(dev.baseline_state(), DisplayedBaselineState::Updating);
    dev.on_request(conn, &data).unwrap();
    dev.on_request(conn, &[0x00, 0x72, 0x00, 0x77, 0x77, 0x88, 0x88])
        .unwrap();
    let ticket3 = dev.take_refresh_ticket(conn).unwrap();
    let rej_reply = dev
        .complete_refresh_with_ticket(ticket3, RefreshOutcome::RejectedBeforePanelMutation)
        .unwrap();
    assert!(!rej_reply.image_complete);
    assert_eq!(
        dev.baseline_state(),
        DisplayedBaselineState::Known(NonZeroU32::new(0x5555_6666).unwrap())
    );

    // Transfer 4 reports FailedAfterPanelMutation -> transitions to Unknown!
    dev.on_request(conn, &[0x00, 0x70]).unwrap();
    dev.on_request(conn, &data).unwrap();
    dev.on_request(conn, &[0x00, 0x72, 0x00, 0x99, 0x99, 0xAA, 0xAA])
        .unwrap();
    let ticket4 = dev.take_refresh_ticket(conn).unwrap();
    dev.complete_refresh_with_ticket(ticket4, RefreshOutcome::FailedAfterPanelMutation)
        .unwrap();
    assert_eq!(dev.baseline_state(), DisplayedBaselineState::Unknown);
}

#[test]
#[should_panic(expected = "RefreshTicket dropped without")]
fn refresh_ticket_linear_drop_bomb_panics_on_silent_drop() {
    let display = DisplayConfiguration {
        width: 16,
        height: 8,
        color_scheme: 0,
        supports_partial: false,
    };
    let mut dev = SharedDevice::<16>::new(display).unwrap();
    let conn = dev.connect().unwrap();
    dev.on_request(conn, &[0x00, 0x70]).unwrap();
    let mut data = [0u8; 18];
    data[1] = 0x71;
    dev.on_request(conn, &data).unwrap();
    dev.on_request(conn, &[0x00, 0x72]).unwrap();
    let _leaked_ticket = dev.take_refresh_ticket(conn).unwrap();
    // Dropping `_leaked_ticket` without `complete_refresh_with_ticket` or `retire()` must panic!
}

#[test]
fn r11_same_owner_start_replaces_receiving_but_not_refreshing_and_malformed_preserves_active() {
    let (blob, blob_len) = build_test_flex_blob();
    let display = DisplayConfiguration {
        width: 64,
        height: 32,
        color_scheme: 0,
        supports_partial: true,
    };
    let mut dev = SharedDevice::<512>::new(display).unwrap();
    let owner = dev.connect().unwrap();
    let foreign = dev.connect().unwrap();

    // Start transfer 1 and stream 4 bytes.
    assert!(dev.on_request(owner, &[0x00, 0x70]).unwrap().is_ack());
    assert_eq!(
        dev.on_request(owner, &[0x00, 0x71, 1, 2, 3, 4])
            .unwrap()
            .data_offset,
        Some(0)
    );

    // Malformed 0x0085 (reserved bit 0x20) from owner returns FF 85 01 01 and leaves transfer 1 active!
    let (bad_reply, _) = dev
        .handle_drive_write_start(
            owner,
            &[0x00, 0x85, 0x01, 0x00, 0x20, 0x00, 0x00],
            &blob[..blob_len],
        )
        .unwrap();
    assert_eq!(bad_reply.response(), &[0xFF, 0x85, 0x01, 0x01]);
    assert!(!bad_reply.abort_pending);
    assert_eq!(
        dev.on_request(owner, &[0x00, 0x71, 5, 6])
            .unwrap()
            .data_offset,
        Some(4)
    );

    // Valid same-owner retry START while Receiving aborts transfer 1 and admits replacement!
    let rep = dev.on_request(owner, &[0x00, 0x70]).unwrap();
    assert!(rep.is_ack());
    assert!(rep.abort_pending);
    assert!(rep.begin_frame_pending);
    assert_eq!(
        dev.on_request(owner, &[0x00, 0x71, 9, 9])
            .unwrap()
            .data_offset,
        Some(0)
    );

    // Foreign START is ALWAYS rejected with Busy (`OD_ERR_PANEL_BUSY = 0x09`) without disturbing owner.
    let busy = dev.on_request(foreign, &[0x00, 0x70]).unwrap();
    assert_eq!(busy.response(), &[0xFF, 0x70, 0x09]);
    assert!(!busy.abort_pending);
    assert_eq!(
        dev.on_request(owner, &[0x00, 0x71, 8, 8])
            .unwrap()
            .data_offset,
        Some(2)
    );

    // Preflight-invalid 0x0085 (G05 RECT without ETAG) from owner also leaves active transfer untouched!
    let (bad_rect, _) = dev
        .handle_drive_write_start(
            owner,
            &[
                0x00, 0x85, 0x01, 0x01, 0x10, 0x00, 0x00, 0, 0, 0, 0, 16, 0, 8, 0,
            ],
            &blob[..blob_len],
        )
        .unwrap();
    assert_eq!(bad_rect.response(), &[0xFF, 0x85, 0x01, 0x01]);
    assert!(!bad_rect.abort_pending);
    assert_eq!(
        dev.on_request(owner, &[0x00, 0x71, 7, 7])
            .unwrap()
            .data_offset,
        Some(4)
    );

    // Via `dispatch_upload_start_with_sink`, same-owner replacement calls `sink.abort()`
    // ONCE and clears `out.reply.abort_pending` so downstream BLE/TCP loops never double-abort!
    dev.abort_upload(owner);
    let mut scratch = [0u8; 1024];
    let mut chunk_buf = [0u8; 64];
    let mut sink = RecordingSink::default();
    let out1 = block_on(dev.dispatch_upload_start_with_sink(
        owner,
        &[0x00, 0x70],
        &blob[..blob_len],
        20,
        display,
        false,
        &mut scratch,
        &mut chunk_buf,
        &mut sink,
    ))
    .unwrap()
    .unwrap();
    assert!(out1.reply.begin_frame_pending);
    assert!(!out1.reply.abort_pending);
    assert_eq!(sink.abort_calls, 0);
    assert_eq!(sink.begin_calls, 1);

    let out2 = block_on(dev.dispatch_upload_start_with_sink(
        owner,
        &[0x00, 0x70],
        &blob[..blob_len],
        21,
        display,
        false,
        &mut scratch,
        &mut chunk_buf,
        &mut sink,
    ))
    .unwrap()
    .unwrap();
    assert!(out2.reply.begin_frame_pending);
    assert!(
        !out2.reply.abort_pending,
        "dispatch_upload_start_with_sink must clear abort_pending after running sink.abort()"
    );
    assert_eq!(sink.abort_calls, 1);
    assert_eq!(sink.begin_calls, 2);
}
