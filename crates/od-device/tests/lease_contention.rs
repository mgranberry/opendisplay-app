//! Two-client BLE + TCP contention trace tests (`OD-102` / `OD-174`).
//!
//! Verifies that competing transport connections cannot steal an active upload,
//! corrupt staged display bytes, mutate physical panel state while another
//! transport holds a [`SharedDisplayPool`] lease, or accept stale erase
//! completions across [`OtaSlotGuard`] generations.

use core::future::Future;
use core::pin::pin;
use core::task::{Context, Poll, Waker};

use od_device::lease::SharedDisplayPool;
use od_device::ota::{OtaEraseResponse, OtaSlotGuard};
use od_device::{
    DeviceError, DisplayConfiguration, DisplaySink, PartialRect, RefreshMode, SharedCommittedEtag,
    SharedDevice,
};
use od_proto::generated::wire_constants as wire;

const TEST_DISPLAY: DisplayConfiguration = DisplayConfiguration {
    width: 16,
    height: 8,
    color_scheme: wire::ColorScheme::Mono as u8,
    supports_partial: true,
};

fn poll_once<F: Future>(fut: F) -> Option<F::Output> {
    let mut fut = pin!(fut);
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    match fut.as_mut().poll(&mut cx) {
        Poll::Ready(v) => Some(v),
        Poll::Pending => None,
    }
}

struct RecordingSink {
    buffer: [u8; 16],
    drive_mode: Option<u8>,
    temp_c: i8,
    keep_awake: bool,
    rail_on: bool,
    block_refresh_once: bool,
    refreshes: usize,
    aborts: usize,
}

impl RecordingSink {
    fn new(block_refresh_once: bool) -> Self {
        Self {
            buffer: [0u8; 16],
            drive_mode: None,
            temp_c: 25,
            keep_awake: false,
            rail_on: false,
            block_refresh_once,
            refreshes: 0,
            aborts: 0,
        }
    }
}

impl DisplaySink for RecordingSink {
    type Error = ();

    async fn preheat(&mut self) {
        self.rail_on = true;
    }

    async fn begin_frame(
        &mut self,
        _display: DisplayConfiguration,
        _partial_rect: Option<PartialRect>,
    ) -> Result<(), ()> {
        self.rail_on = true;
        Ok(())
    }

    async fn write_chunk(&mut self, offset: usize, packed: &[u8]) -> Result<(), ()> {
        let end = offset.checked_add(packed.len()).ok_or(())?;
        if end > self.buffer.len() {
            return Err(());
        }
        self.buffer[offset..end].copy_from_slice(packed);
        Ok(())
    }

    async fn refresh(&mut self, _mode: RefreshMode) -> Result<(), ()> {
        if self.block_refresh_once {
            self.block_refresh_once = false;
            core::future::pending::<()>().await;
        }
        self.rail_on = false;
        self.refreshes += 1;
        Ok(())
    }

    async fn abort(&mut self) {
        self.rail_on = false;
        self.aborts += 1;
    }

    fn select_drive_mode(&mut self, mode: Option<u8>) {
        self.drive_mode = mode;
    }

    fn set_keep_awake(&mut self, keep_awake: bool) {
        self.keep_awake = keep_awake;
    }

    fn set_temperature_c(&mut self, temp_c: i8) {
        self.temp_c = temp_c;
    }

    fn validate_config_commit(&mut self, _blob: &[u8]) -> bool {
        true
    }
}

#[test]
fn ble_and_tcp_clients_contending_on_shared_device_cannot_steal_or_corrupt_upload() {
    let mut device = SharedDevice::<16>::new(TEST_DISPLAY).expect("device init");
    let ble_gen = device.connect().expect("BLE connect");
    let tcp_gen = device.connect().expect("TCP connect");
    assert_ne!(ble_gen, tcp_gen);

    let start_cmd = [0u8, wire::CMD_DIRECT_WRITE_START as u8];
    let end_cmd = [0u8, wire::CMD_DIRECT_WRITE_END as u8];

    // 1. BLE starts an upload and streams the first half of the 16-byte frame.
    let start_reply = device.on_request(ble_gen, &start_cmd).expect("BLE start");
    assert_eq!(
        start_reply.response(),
        &[wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8]
    );
    assert!(device.is_upload_active());

    let mut staged = [0u8; 16];
    let mut ble_chunk1 = [0u8; 10];
    ble_chunk1[1] = wire::CMD_DIRECT_WRITE_DATA as u8;
    ble_chunk1[2..].fill(0xAA);
    let data1_reply = device
        .on_request_with_sink(ble_gen, &ble_chunk1, |offset, bytes| {
            let off = offset as usize;
            staged[off..off + bytes.len()].copy_from_slice(bytes);
        })
        .expect("BLE chunk 1");
    assert_eq!(data1_reply.data_offset, Some(0));
    assert_eq!(&staged[..8], &[0xAA; 8]);

    // 2. Competing TCP client tries START, DATA, END, abort_upload, and complete_refresh.
    //    Every attempt must fail/NACK without touching BLE's staged bytes or ownership.
    let tcp_start_nack = device
        .on_request(tcp_gen, &start_cmd)
        .expect("TCP start returns NACK");
    assert_eq!(
        tcp_start_nack.response(),
        &[
            wire::RESP_NACK as u8,
            wire::CMD_DIRECT_WRITE_START as u8,
            wire::OD_ERR_PANEL_BUSY as u8,
        ]
    );

    let mut tcp_corrupt_chunk = [0u8; 10];
    tcp_corrupt_chunk[1] = wire::CMD_DIRECT_WRITE_DATA as u8;
    tcp_corrupt_chunk[2..].fill(0xFF);
    let tcp_data_nack = device
        .on_request_with_sink(tcp_gen, &tcp_corrupt_chunk, |_, _| {
            panic!("competing TCP client must never reach display sink");
        })
        .expect("TCP data returns NACK");
    assert_eq!(
        tcp_data_nack.response(),
        &[wire::RESP_NACK as u8, wire::CMD_DIRECT_WRITE_DATA as u8]
    );

    let tcp_end_nack = device
        .on_request(tcp_gen, &end_cmd)
        .expect("TCP end returns NACK");
    assert_eq!(
        tcp_end_nack.response(),
        &[wire::RESP_NACK as u8, wire::CMD_DIRECT_WRITE_END as u8]
    );
    assert!(!device.abort_upload(tcp_gen));
    assert_eq!(
        device.complete_refresh(tcp_gen, true),
        Err(DeviceError::InvalidRequest)
    );
    assert!(device.is_upload_active());
    assert_eq!(&staged[..8], &[0xAA; 8]);
    assert_eq!(&staged[8..], &[0x00; 8]);

    // 3. BLE finishes the second half and commits the refresh cleanly.
    let mut ble_chunk2 = [0u8; 10];
    ble_chunk2[1] = wire::CMD_DIRECT_WRITE_DATA as u8;
    ble_chunk2[2..].fill(0x55);
    let data2_reply = device
        .on_request_with_sink(ble_gen, &ble_chunk2, |offset, bytes| {
            let off = offset as usize;
            staged[off..off + bytes.len()].copy_from_slice(bytes);
        })
        .expect("BLE chunk 2");
    assert_eq!(data2_reply.data_offset, Some(8));

    let end_reply = device.on_request(ble_gen, &end_cmd).expect("BLE end");
    assert!(end_reply.refresh_pending);
    assert_eq!(
        end_reply.response(),
        &[wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_END as u8]
    );

    let refresh_reply = device
        .complete_refresh(ble_gen, true)
        .expect("BLE complete refresh");
    assert!(refresh_reply.image_complete);
    assert_eq!(
        refresh_reply.response(),
        &[
            wire::RESP_ACK as u8,
            wire::RESP_DIRECT_WRITE_REFRESH_SUCCESS as u8
        ]
    );
    assert!(!device.is_upload_active());
    assert_eq!(&staged[..8], &[0xAA; 8]);
    assert_eq!(&staged[8..], &[0x55; 8]);

    // 4. BLE disconnects; stale BLE generation is permanently retired while TCP can now upload.
    assert!(!device.disconnect(ble_gen));
    assert_eq!(
        device.on_request(ble_gen, &start_cmd),
        Err(DeviceError::RetiredConnection)
    );

    let tcp_start_ok = device
        .on_request(tcp_gen, &start_cmd)
        .expect("TCP start after BLE completes");
    assert_eq!(
        tcp_start_ok.response(),
        &[wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8]
    );
    let mut tcp_full = [0u8; 18];
    tcp_full[1] = wire::CMD_DIRECT_WRITE_DATA as u8;
    tcp_full[2..].fill(0x3C);
    device
        .on_request_with_sink(tcp_gen, &tcp_full, |offset, bytes| {
            let off = offset as usize;
            staged[off..off + bytes.len()].copy_from_slice(bytes);
        })
        .expect("TCP full frame");
    let tcp_end = device.on_request(tcp_gen, &end_cmd).expect("TCP end");
    assert!(tcp_end.refresh_pending);
    let tcp_done = device.complete_refresh(tcp_gen, true).expect("TCP refresh");
    assert!(tcp_done.image_complete);
    assert_eq!(staged, [0x3C; 16]);
}

#[test]
fn ble_and_tcp_shared_display_pool_contention_and_cancelled_refresh_trace() {
    static SHARED_ETAG: SharedCommittedEtag = SharedCommittedEtag::new();

    let mut ble_dev = SharedDevice::<16>::new(TEST_DISPLAY)
        .expect("BLE device")
        .with_shared_etag(&SHARED_ETAG);
    let mut tcp_dev = SharedDevice::<16>::new(TEST_DISPLAY)
        .expect("TCP device")
        .with_shared_etag(&SHARED_ETAG);

    let ble_gen = ble_dev.connect().expect("BLE connect");
    let tcp_gen = tcp_dev.connect().expect("TCP connect");

    let pool = SharedDisplayPool::new(RecordingSink::new(true));
    let (mut ble_sink, mut tcp_sink) = pool.try_split().expect("pool splits once");
    assert!(pool.try_split().is_none(), "second split must be rejected");

    let start_cmd = [0u8, wire::CMD_DIRECT_WRITE_START as u8];
    let end_cmd = [0u8, wire::CMD_DIRECT_WRITE_END as u8];

    // 1. BLE acquires the physical display lease and streams chunk 1.
    ble_sink.select_drive_mode(Some(2));
    ble_sink.set_temperature_c(19);
    assert_eq!(
        poll_once(ble_sink.begin_frame(TEST_DISPLAY, None)),
        Some(Ok(()))
    );
    assert_eq!(
        ble_dev.on_request(ble_gen, &start_cmd).unwrap().response(),
        &[wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8]
    );
    let mut ble_chunk = [0u8; 10];
    ble_chunk[1] = wire::CMD_DIRECT_WRITE_DATA as u8;
    ble_chunk[2..].fill(0x11);
    let mut scratch = [0u8; 16];
    let chunk_reply = poll_once(ble_dev.on_request_with_display_sink(
        ble_gen,
        &ble_chunk,
        &mut scratch,
        &mut ble_sink,
    ))
    .expect("chunk resolves immediately")
    .expect("BLE chunk write succeeds");
    assert_eq!(chunk_reply.data_offset, Some(0));

    // 2. Competing TCP transport attempts to mutate panel settings, validate config,
    //    begin_frame, and write_chunk while BLE owns the physical lease.
    tcp_sink.select_drive_mode(Some(0));
    tcp_sink.set_temperature_c(-10);
    tcp_sink.set_keep_awake(true);
    assert!(tcp_sink.validate_begin_frame(TEST_DISPLAY, None).is_err());
    assert!(!tcp_sink.validate_config_commit(&[1, 2, 3]));
    assert_eq!(
        poll_once(tcp_sink.begin_frame(TEST_DISPLAY, None)),
        Some(Err(()))
    );
    assert_eq!(
        poll_once(tcp_sink.write_chunk(0, &[0xFF; 8])),
        Some(Err(()))
    );

    // 3. Simulate BLE `refresh` cancelled mid-await (dropped while Pending):
    //    the physical lease MUST remain held until BLE runs `abort()`.
    assert_eq!(poll_once(ble_sink.refresh(RefreshMode::Fast)), None);
    assert!(
        tcp_sink.validate_begin_frame(TEST_DISPLAY, None).is_err(),
        "TCP must remain blocked after cancelled BLE refresh until abort() powers down rail"
    );
    assert_eq!(
        poll_once(tcp_sink.begin_frame(TEST_DISPLAY, None)),
        Some(Err(()))
    );

    // 4. BLE aborts its cancelled upload and powers down the panel rail, releasing the lease.
    assert!(ble_dev.abort_upload(ble_gen));
    assert_eq!(poll_once(ble_sink.abort()), Some(()));

    // 5. TCP now acquires the physical panel cleanly and completes a full upload.
    assert_eq!(
        poll_once(tcp_sink.begin_frame(TEST_DISPLAY, None)),
        Some(Ok(()))
    );
    assert_eq!(
        tcp_dev.on_request(tcp_gen, &start_cmd).unwrap().response(),
        &[wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8]
    );
    let mut tcp_frame = [0u8; 18];
    tcp_frame[1] = wire::CMD_DIRECT_WRITE_DATA as u8;
    tcp_frame[2..].fill(0x22);
    poll_once(tcp_dev.on_request_with_display_sink(
        tcp_gen,
        &tcp_frame,
        &mut scratch,
        &mut tcp_sink,
    ))
    .expect("TCP chunk resolves")
    .expect("TCP chunk succeeds");
    let tcp_end = tcp_dev.on_request(tcp_gen, &end_cmd).expect("TCP end");
    assert!(tcp_end.refresh_pending);
    assert_eq!(poll_once(tcp_sink.refresh(RefreshMode::Full)), Some(Ok(())));
    let tcp_refresh = tcp_dev
        .complete_refresh(tcp_gen, true)
        .expect("TCP complete_refresh");
    assert!(tcp_refresh.image_complete);
    assert!(!tcp_dev.is_upload_active());
}

#[test]
fn ble_and_tcp_ota_slot_lease_contention_and_stale_erase_fencing() {
    let guard = OtaSlotGuard::new();

    // BLE (tag 1) acquires the DFU slot; TCP (tag 2) is rejected as Busy.
    let ble_lease = guard.try_acquire_lease(1).expect("BLE acquires OTA slot");
    let ble_gen = ble_lease.generation();
    assert_eq!(ble_gen, 1);
    assert!(guard.is_owned_by(1, ble_gen));
    assert!(guard.try_acquire_lease(2).is_none());

    // Erase response with wrong generation or wrong offset is dropped.
    let wrong_gen = OtaEraseResponse {
        generation: 0,
        offset: 0,
        result: Ok(()),
    };
    let wrong_offset = OtaEraseResponse {
        generation: ble_gen,
        offset: 4096,
        result: Ok(()),
    };
    let matching = OtaEraseResponse {
        generation: ble_gen,
        offset: 0,
        result: Ok(()),
    };
    assert_eq!(ble_lease.match_erase_response(wrong_gen, 0), None);
    assert_eq!(ble_lease.match_erase_response(wrong_offset, 0), None);
    assert_eq!(ble_lease.match_erase_response(matching, 0), Some(Ok(())));

    // BLE aborts and drops its lease; TCP acquires with a bumped generation.
    drop(ble_lease);
    let tcp_lease = guard
        .try_acquire_lease(2)
        .expect("TCP acquires OTA slot after BLE drop");
    let tcp_gen = tcp_lease.generation();
    assert!(tcp_gen > ble_gen);
    assert!(guard.is_owned_by(2, tcp_gen));

    // Late BLE release or late BLE erase completion cannot disrupt TCP's active slot lease.
    assert!(!guard.release(1, ble_gen));
    assert!(guard.is_owned_by(2, tcp_gen));
    assert_eq!(tcp_lease.match_erase_response(matching, 0), None);

    tcp_lease.release();
    assert!(!guard.is_owned_by(2, tcp_gen));
}
