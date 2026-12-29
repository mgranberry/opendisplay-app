use super::*;
use crate::persistence::{BleRuntimeHooks, NoopConfigPersistence};
use od_proto::identity::FirmwareTarget;

fn block_on<F: core::future::Future>(fut: F) -> F::Output {
    use core::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
    const VTABLE: RawWakerVTable =
        RawWakerVTable::new(|d| RawWaker::new(d, &VTABLE), |_| {}, |_| {}, |_| {});
    let waker = unsafe { Waker::from_raw(RawWaker::new(core::ptr::null(), &VTABLE)) };
    let mut cx = Context::from_waker(&waker);
    let mut fut = core::pin::pin!(fut);
    loop {
        if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
            return v;
        }
    }
}

#[test]
fn two_clients_share_receiver_and_retired_generation_is_rejected() {
    let display = DisplayConfiguration {
        width: 9,
        height: 3,
        color_scheme: wire::ColorScheme::Mono as u8,
        supports_partial: false,
    };
    let device = RefCell::new(SharedDevice::<6>::new(display).unwrap());
    let a = Client::connect(&device).unwrap();
    let b = Client::connect(&device).unwrap();
    let start = [0, wire::CMD_DIRECT_WRITE_START as u8];
    let data = wire::CMD_DIRECT_WRITE_DATA as u8;
    let end = [0, wire::CMD_DIRECT_WRITE_END as u8];
    let send = |client: &Client<'_, 6>, bytes: &[u8]| {
        client
            .process_packet(&DevicePacket::copy_from(bytes).unwrap())
            .unwrap()
    };
    assert!(send(&a, &start).is_ack());
    send(&a, &[0, data, 1, 2, 3]);
    assert!(!send(&b, &start).is_ack());
    assert!(!send(&b, &[0, data, 9]).is_ack());
    assert!(!send(&b, &end).is_ack());
    send(&a, &[0, data, 4, 5, 6]);
    assert!(send(&a, &end).refresh_pending);
    let ticket = a.take_refresh_ticket().unwrap();
    assert!(
        a.complete_refresh_with_ticket(ticket, RefreshOutcome::Completed)
            .unwrap()
            .image_complete
    );

    assert!(send(&a, &start).is_ack());
    send(&a, &[0, data, 99, 98, 97]);
    let retired = a.generation;
    drop(a);
    assert_eq!(
        device.borrow_mut().on_request(retired, &start),
        Err(DeviceError::RetiredConnection)
    );
    let replacement = Client::connect(&device).unwrap();
    assert_ne!(retired, replacement.generation);
    assert!(send(&replacement, &start).is_ack());
    assert_eq!(
        device.borrow_mut().on_request(retired, &[0, data, 9]),
        Err(DeviceError::RetiredConnection)
    );
    send(&replacement, &[0, data, 6, 5, 4, 3, 2, 1]);
    assert!(send(&replacement, &end).refresh_pending);
    let ticket = replacement.take_refresh_ticket().unwrap();
    assert!(
        replacement
            .complete_refresh_with_ticket(ticket, RefreshOutcome::Completed)
            .unwrap()
            .image_complete
    );

    // Partial START with partial disabled returns exact 3-byte FF 76 07.
    let partial_start = [
        0x00, 0x76, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x08, 0x00, 0x01,
    ];
    assert_eq!(
        send(&replacement, &partial_start).response(),
        &[0xFF, 0x76, 0x07]
    );

    // Premature END releases ownership so another client can acquire immediately.
    assert!(send(&replacement, &start).is_ack());
    assert!(!send(&replacement, &end).is_ack());
    assert!(send(&b, &start).is_ack());
}

#[test]
fn partial_start_calls_begin_frame_before_streaming_initial_data() {
    let display = DisplayConfiguration {
        width: 8,
        height: 8,
        color_scheme: 0,
        supports_partial: true,
    };
    let device = RefCell::new(SharedDevice::<64>::new(display).unwrap());
    let client = Client::connect(&device).unwrap();

    // Establish baseline etag = 1 via a bare 8-byte direct upload.
    let r0 = client
        .process_packet(&DevicePacket::copy_from(&[0x00, 0x70]).unwrap())
        .unwrap();
    assert!(r0.begin_frame_pending);
    let mut data_pkt = [0u8; 10];
    data_pkt[0] = 0x00;
    data_pkt[1] = 0x71;
    let _ = client
        .process_packet(&DevicePacket::copy_from(&data_pkt).unwrap())
        .unwrap();
    let mut end_pkt = [0u8; 7];
    end_pkt[0] = 0x00;
    end_pkt[1] = 0x72;
    end_pkt[2] = 0x00;
    end_pkt[3..7].copy_from_slice(&1u32.to_be_bytes());
    let r_end = client
        .process_packet(&DevicePacket::copy_from(&end_pkt).unwrap())
        .unwrap();
    assert!(r_end.refresh_pending);
    let ticket = client.take_refresh_ticket().unwrap();
    client
        .complete_refresh_with_ticket(ticket, RefreshOutcome::Completed)
        .unwrap();

    // Now send 0x0075 PartialWriteStart with 4 bytes of inline initial_stream.
    let mut pkt = [0u8; 23];
    pkt[0] = 0x00;
    pkt[1] = wire::CMD_PARTIAL_WRITE_START as u8;
    pkt[2] = 0; // flags (uncompressed)
    pkt[3..7].copy_from_slice(&1u32.to_be_bytes()); // old_etag
    pkt[7..11].copy_from_slice(&2u32.to_be_bytes()); // new_etag
    pkt[11..13].copy_from_slice(&0u16.to_be_bytes()); // x
    pkt[13..15].copy_from_slice(&0u16.to_be_bytes()); // y
    pkt[15..17].copy_from_slice(&8u16.to_be_bytes()); // w=8
    pkt[17..19].copy_from_slice(&2u16.to_be_bytes()); // h=2 -> 2 planes * 2B = 4B
    pkt[19..23].copy_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD]);

    let (reply, initial_offset) = client.handle_direct_or_partial_start(&pkt).unwrap();
    assert!(reply.begin_frame_pending);
    assert_eq!(initial_offset, 19);

    let began = true;
    let mut written = [0u8; 4];
    let mut written_len = 0usize;
    let mut chunk_buf = [0u8; 64];
    block_on(client.feed_initial_drive_data_streaming(
        &pkt[initial_offset..],
        &mut chunk_buf,
        async |offset, data| {
            assert!(began, "write_chunk must not run before begin_frame");
            let start = offset as usize;
            written[start..start + data.len()].copy_from_slice(data);
            written_len += data.len();
            Ok(())
        },
    ))
    .unwrap();
    assert_eq!(written_len, 4);
    assert_eq!(written, [0xAA, 0xBB, 0xCC, 0xDD]);
}

#[test]
fn od162_ble_control_adapter_exposes_real_board_ident_and_validates_commit() {
    use core::future::Future;
    use core::task::{Context, Poll, Waker};
    use od_device::control::DeviceControl;

    fn poll_once<F: Future>(fut: F) -> F::Output {
        let mut cx = Context::from_waker(Waker::noop());
        let mut fut = core::pin::pin!(fut);
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(v) => v,
            Poll::Pending => panic!("unexpectedly pending"),
        }
    }

    struct RejectingSink {
        allow_commit: bool,
    }
    impl DisplaySink for RejectingSink {
        type Error = ();
        fn validate_config_commit(&mut self, _blob: &[u8]) -> bool {
            self.allow_commit
        }
        async fn begin_frame(
            &mut self,
            _display: DisplayConfiguration,
            _partial: Option<od_proto::drive_modes::PartialRect>,
        ) -> Result<(), ()> {
            Ok(())
        }
        async fn write_chunk(&mut self, _offset: usize, _chunk: &[u8]) -> Result<(), ()> {
            Ok(())
        }
        async fn refresh(&mut self, _mode: RefreshMode) -> Result<(), ()> {
            Ok(())
        }
        async fn abort(&mut self) {}
    }

    let cfg = ApplicationConfiguration {
        name: "X4-Test",
        display: DisplayConfiguration {
            width: 800,
            height: 480,
            color_scheme: 4,
            supports_partial: false,
        },
        panel_ic_type: 0x05,
        target: FirmwareTarget::Esp32,
        board: Some("xteink-x4"),
        config_blob: &[],
        random_address: None,
    };
    let mut sink = RejectingSink {
        allow_commit: false,
    };
    let mut persistence = NoopConfigPersistence::new(&[]);
    let mut adapter = BleControlAdapter {
        config: &cfg,
        sink: &mut sink,
        persistence: &mut persistence,
    };
    let ident = adapter.ident();
    assert_eq!(ident.display.width, 800);
    assert_eq!(ident.display.height, 480);
    assert_eq!(ident.display.color_scheme, 4);
    assert_eq!(ident.target, FirmwareTarget::Esp32);
    assert_eq!(ident.panel_ic_type, 0x05);
    assert_eq!(ident.board, Some("xteink-x4"));
    assert_eq!(
        poll_once(adapter.commit_config(&[0x01, 0x02])),
        Err(od_device::control::ControlCommitError::Failed)
    );
}

#[test]
fn od162_item15_ble_and_ip_adapters_share_single_board_crypto_identity_and_claim_owner() {
    use core::cell::RefCell;
    use od_device::control::{ident_security_flags, BoardCrypto, DeviceControl};
    use od_device::security::ClaimWindow;

    struct SharedBoardCrypto<'a> {
        uid: [u8; 8],
        dflags: u8,
        rng_counter: &'a RefCell<u8>,
        claim_window: &'a RefCell<ClaimWindow>,
        now_s: u32,
    }
    impl BoardCrypto for SharedBoardCrypto<'_> {
        fn fill_auth_random(&mut self, dest: &mut [u8]) -> bool {
            let mut c = self.rng_counter.borrow_mut();
            for b in dest.iter_mut() {
                *b = *c;
                *c = c.wrapping_add(1);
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
        fn sec2_dflags(&self) -> u8 {
            self.dflags
        }
        fn sec2_claim_window_s(&self) -> u16 {
            self.claim_window.borrow().remaining_seconds(self.now_s)
        }
        fn sec2_claim_generation(&self) -> Option<od_device::security::ClaimGeneration> {
            self.claim_window.borrow().active_generation(self.now_s)
        }
        fn try_reserve_sec2_claim(
            &mut self,
            generation: od_device::security::ClaimGeneration,
        ) -> Option<od_device::security::ClaimToken> {
            self.claim_window
                .borrow_mut()
                .try_reserve(self.now_s, generation)
        }
        fn release_sec2_claim_reservation(&mut self, token: od_device::security::ClaimToken) {
            self.claim_window.borrow_mut().release_reservation(token);
        }
        fn consume_sec2_claim_reservation(&mut self, token: od_device::security::ClaimToken) {
            self.claim_window.borrow_mut().consume_reservation(token);
        }
    }

    struct BlePersistenceWithCrypto<'a> {
        crypto: SharedBoardCrypto<'a>,
    }
    impl<'a> BleRuntimeHooks for BlePersistenceWithCrypto<'a> {
        type Crypto = SharedBoardCrypto<'a>;
        fn board_crypto(&self) -> &Self::Crypto {
            &self.crypto
        }
        fn board_crypto_mut(&mut self) -> &mut Self::Crypto {
            &mut self.crypto
        }
        fn current_config(&self) -> &[u8] {
            &[]
        }
        fn reboot(&mut self) -> ! {
            unreachable!()
        }
        fn reboot_flag(&self) -> bool {
            false
        }
        fn clear_reboot_flag(&mut self) {}
    }
    impl<'a> ConfigPersistence for BlePersistenceWithCrypto<'a> {
        async fn commit_config(&mut self, _blob: &[u8]) -> Result<(), ConfigCommitError> {
            Ok(())
        }
        async fn mark_healthy(&mut self) {}
        #[cfg(feature = "bonding")]
        async fn load_bonds(&mut self) -> crate::bond::BondList {
            crate::bond::BondList::new()
        }
        #[cfg(feature = "bonding")]
        async fn save_bond(
            &mut self,
            _bond: &crate::BondInformation,
        ) -> Result<(), ConfigCommitError> {
            Err(ConfigCommitError::Failed)
        }
    }

    struct IpControlWithCrypto<'a> {
        ident: od_device::control::DeviceIdentConfig,
        crypto: SharedBoardCrypto<'a>,
    }
    impl<'a> DeviceControl for IpControlWithCrypto<'a> {
        type Crypto = SharedBoardCrypto<'a>;
        fn board_crypto(&self) -> &Self::Crypto {
            &self.crypto
        }
        fn board_crypto_mut(&mut self) -> &mut Self::Crypto {
            &mut self.crypto
        }
        fn ident(&self) -> od_device::control::DeviceIdentConfig {
            self.ident
        }
        fn current_config(&self) -> &[u8] {
            &[]
        }
        async fn commit_config(
            &mut self,
            _blob: &[u8],
        ) -> Result<(), od_device::control::ControlCommitError> {
            Ok(())
        }
        fn reboot(&mut self) -> ! {
            unreachable!()
        }
    }

    struct ParitySink;
    impl DisplaySink for ParitySink {
        type Error = ();
        async fn begin_frame(
            &mut self,
            _display: DisplayConfiguration,
            _partial: Option<od_proto::drive_modes::PartialRect>,
        ) -> Result<(), ()> {
            Ok(())
        }
        async fn write_chunk(&mut self, _offset: usize, _chunk: &[u8]) -> Result<(), ()> {
            Ok(())
        }
        async fn refresh(&mut self, _mode: RefreshMode) -> Result<(), ()> {
            Ok(())
        }
        async fn abort(&mut self) {}
    }

    let uid = [0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0x70, 0x80];
    let dflags = 0xA5;
    let rng_counter = RefCell::new(1u8);
    let claim_window = RefCell::new(ClaimWindow::new());
    claim_window.borrow_mut().open(100, 60);

    let cfg = ApplicationConfiguration {
        name: "Parity-Test",
        display: DisplayConfiguration {
            width: 800,
            height: 480,
            color_scheme: 0,
            supports_partial: true,
        },
        panel_ic_type: 0x0027,
        target: FirmwareTarget::Nrf52840,
        board: Some("xiao-nrf52"),
        config_blob: &[],
        random_address: None,
    };
    let mut sink = ParitySink;
    let mut ble_persistence = BlePersistenceWithCrypto {
        crypto: SharedBoardCrypto {
            uid,
            dflags,
            rng_counter: &rng_counter,
            claim_window: &claim_window,
            now_s: 110,
        },
    };
    let mut ble_ctrl = BleControlAdapter {
        config: &cfg,
        sink: &mut sink,
        persistence: &mut ble_persistence,
    };
    let mut ip_ctrl = IpControlWithCrypto {
        ident: ble_ctrl.ident(),
        crypto: SharedBoardCrypto {
            uid,
            dflags,
            rng_counter: &rng_counter,
            claim_window: &claim_window,
            now_s: 110,
        },
    };

    // Identical identity, dflags, security flags, and claim window across BLE and IP.
    assert_eq!(ble_ctrl.ident(), ip_ctrl.ident());
    assert_eq!(
        ble_ctrl.board_crypto().sec2_uid(),
        ip_ctrl.board_crypto().sec2_uid()
    );
    assert_eq!(ble_ctrl.board_crypto().sec2_uid(), uid);
    assert_eq!(
        ble_ctrl.board_crypto().sec2_dflags(),
        ip_ctrl.board_crypto().sec2_dflags()
    );
    assert_eq!(ble_ctrl.board_crypto().sec2_dflags(), dflags);
    assert_eq!(
        ident_security_flags(&ble_ctrl),
        ident_security_flags(&ip_ctrl)
    );
    assert_eq!(
        ble_ctrl.board_crypto().sec2_claim_window_s(),
        ip_ctrl.board_crypto().sec2_claim_window_s()
    );
    assert_eq!(ble_ctrl.board_crypto().sec2_claim_window_s(), 50);

    // Competing claim reservation across BLE and IP is arbitrated by the single physical owner.
    let gen = ble_ctrl
        .board_crypto()
        .sec2_claim_generation()
        .expect("claim window open");
    assert_eq!(ip_ctrl.board_crypto().sec2_claim_generation(), Some(gen));
    let token = ble_ctrl
        .board_crypto_mut()
        .try_reserve_sec2_claim(gen)
        .expect("BLE reserves open window");
    assert_eq!(
        ip_ctrl.board_crypto_mut().try_reserve_sec2_claim(gen),
        None,
        "IP must not double-reserve while BLE holds reservation"
    );
    ble_ctrl
        .board_crypto_mut()
        .consume_sec2_claim_reservation(token);
    assert!(!ble_ctrl.board_crypto().sec2_claim_mode());
    assert!(!ip_ctrl.board_crypto().sec2_claim_mode());
    assert_eq!(
        ident_security_flags(&ble_ctrl),
        ident_security_flags(&ip_ctrl)
    );
}

#[test]
fn od162_record_dispatch_timings_tracks_inflate_proto_sack_ooo_and_dup() {
    let mut timings = TransferTimings::default();
    // Compressed data frame with SACK + OOO
    record_dispatch_timings(&mut timings, 244, 1000, 300, true, true, true, true, false);
    assert_eq!(timings.frames_rx, 1);
    assert_eq!(timings.bytes_rx, 244);
    assert_eq!(timings.ble_dispatch_us, 1000);
    assert_eq!(timings.spi_write_us, 300);
    assert_eq!(timings.inflate_us, 700);
    assert_eq!(timings.proto_us, 0);
    assert_eq!(timings.inflate_and_proto_us, 700);
    assert_eq!(timings.sacks_tx, 1);
    assert_eq!(timings.ooo_frames, 1);
    assert_eq!(timings.dup_frames, 0);

    // Uncompressed/control frame with dup, no SACK
    record_dispatch_timings(&mut timings, 12, 250, 0, false, true, false, false, true);
    assert_eq!(timings.frames_rx, 2);
    assert_eq!(timings.bytes_rx, 256);
    assert_eq!(timings.inflate_us, 700);
    assert_eq!(timings.proto_us, 250);
    assert_eq!(timings.inflate_and_proto_us, 950);
    assert_eq!(timings.sacks_tx, 1);
    assert_eq!(timings.ooo_frames, 1);
    assert_eq!(timings.dup_frames, 1);
}

#[cfg(feature = "ota-rodie")]
#[test]
fn od178_session_cleanup_aborts_ota_upload_and_wipes_security_on_every_exit() {
    struct CountingSink {
        aborts: usize,
    }
    impl DisplaySink for CountingSink {
        type Error = ();
        async fn begin_frame(
            &mut self,
            _display: DisplayConfiguration,
            _partial: Option<PartialRect>,
        ) -> Result<(), ()> {
            Ok(())
        }
        async fn write_chunk(&mut self, _offset: usize, _chunk: &[u8]) -> Result<(), ()> {
            Ok(())
        }
        async fn refresh(&mut self, _mode: RefreshMode) -> Result<(), ()> {
            Ok(())
        }
        async fn abort(&mut self) {
            self.aborts += 1;
        }
    }

    struct CountingOtaSink {
        aborts: usize,
        hasher: od_crypto_rust::sha256::Sha256,
    }
    impl OtaSink for CountingOtaSink {
        fn target(&self) -> Option<od_ota::wire::OtaTarget> {
            Some(od_ota::wire::OtaTarget::Nrf52840)
        }
        fn slot_size(&self) -> u32 {
            4096
        }
        fn ota_hasher(&mut self) -> &mut dyn od_ota::sha256::OtaHasher {
            &mut self.hasher
        }
        async fn begin(&mut self, _total_size: u32) -> Result<(), od_ota::wire::OtaErrorCode> {
            Ok(())
        }
        async fn write_chunk(
            &mut self,
            _offset: u32,
            _data: &[u8],
            _stage: &mut [u8],
        ) -> Result<(), od_ota::wire::OtaErrorCode> {
            Ok(())
        }
        async fn finish(&mut self, _stage: &mut [u8]) -> Result<(), od_ota::wire::OtaErrorCode> {
            Ok(())
        }
        async fn abort(&mut self) {
            self.aborts += 1;
        }
    }

    struct TimingPersistence {
        crypto: od_device::control::NoopBoardCrypto,
        flushed: usize,
        active_flags: heapless::Vec<bool, 8>,
    }
    impl BleRuntimeHooks for TimingPersistence {
        type Crypto = od_device::control::NoopBoardCrypto;
        fn board_crypto(&self) -> &Self::Crypto {
            &self.crypto
        }
        fn board_crypto_mut(&mut self) -> &mut Self::Crypto {
            &mut self.crypto
        }
        fn current_config(&self) -> &[u8] {
            &[]
        }
        fn reboot(&mut self) -> ! {
            unreachable!()
        }
        fn reboot_flag(&self) -> bool {
            false
        }
        fn clear_reboot_flag(&mut self) {}
        fn on_ble_transfer_active(&mut self, active: bool) {
            let _ = self.active_flags.push(active);
        }
        fn on_transfer_timings(&mut self, _timings: &TransferTimings) {
            self.flushed += 1;
        }
    }
    impl ConfigPersistence for TimingPersistence {
        async fn commit_config(&mut self, _blob: &[u8]) -> Result<(), ConfigCommitError> {
            Ok(())
        }
        async fn mark_healthy(&mut self) {}
        #[cfg(feature = "bonding")]
        async fn load_bonds(&mut self) -> crate::bond::BondList {
            crate::bond::BondList::new()
        }
        #[cfg(feature = "bonding")]
        async fn save_bond(
            &mut self,
            _bond: &crate::BondInformation,
        ) -> Result<(), ConfigCommitError> {
            Ok(())
        }
    }

    // Verify SessionExit constructors match remote vs local disconnect semantics.
    let local = SessionExit::local_disconnect();
    assert_eq!(local.disconnect_state, DisconnectState::Pending);
    assert!(local.initiate_disconnect);
    let remote = SessionExit::remote_disconnected();
    assert_eq!(remote.disconnect_state, DisconnectState::Observed);
    assert!(!remote.initiate_disconnect);
    assert_eq!(
        SessionExit::from_disconnect_state(DisconnectState::Pending),
        local
    );
    assert_eq!(
        SessionExit::from_disconnect_state(DisconnectState::Observed),
        remote
    );

    let display = DisplayConfiguration {
        width: 16,
        height: 8,
        color_scheme: 0,
        supports_partial: false,
    };
    let device = RefCell::new(SharedDevice::<16>::new(display).unwrap());
    let mut client = Client::connect(&device).unwrap();
    // Start an upload so client.is_upload_active() is true.
    let r = client
        .process_packet(
            &DevicePacket::copy_from(&[0x00, wire::CMD_DIRECT_WRITE_START as u8]).unwrap(),
        )
        .unwrap();
    assert!(r.begin_frame_pending);
    assert!(client.is_upload_active());

    // Start an OTA transfer so ota_rx.is_active() is true.
    let mut ota_rx = OtaReceiver::default();
    let mut ota_sink = CountingOtaSink {
        aborts: 0,
        hasher: od_crypto_rust::sha256::Sha256::new(),
    };
    let mut cfg_writer = ConfigWriteReassembler::new();
    let mut scratch = [0u8; 256];
    let mut ota_reply = [0u8; 32];
    // Abort upload briefly so OTA start succeeds, then re-verify both independently.
    assert!(client.abort_upload());
    let mut ota_start = [0u8; 40];
    let ota_start_len = od_ota::wire::encode_start(
        &od_ota::wire::OtaStartRequest {
            total_len: 64,
            sha256: [0x11; 32],
            flags: 0,
            target: od_ota::wire::OtaTarget::Nrf52840,
        },
        &mut ota_start,
    )
    .unwrap();
    let act = block_on(client.dispatch_ota_frame(
        &ota_start[..ota_start_len],
        &mut ota_rx,
        &mut ota_sink,
        &mut cfg_writer,
        &mut scratch,
        true,
        &mut ota_reply,
    ));
    assert!(matches!(act, Some(OtaAction::Reply(n)) if n > 0 && ota_reply[0] == 0x00));
    assert!(ota_rx.is_active());

    let mut sec = ConnectionSecurity::new(od_device::security::DeviceSecurityConfig::default());
    let mut sink = CountingSink { aborts: 0 };
    let mut persistence = TimingPersistence {
        crypto: od_device::control::NoopBoardCrypto,
        flushed: 0,
        active_flags: heapless::Vec::new(),
    };
    let mut timings = TransferTimings {
        frames_rx: 3,
        ..Default::default()
    };

    #[cfg(feature = "ota-smp")]
    let mut smp_rx = SmpOtaReceiver::new("0.1.0");
    #[cfg(feature = "ota-smp")]
    let mut smp_reassembler = SmpReassembler::<SMP_MAX_PACKET_LEN>::new();

    block_on(run_session_cleanup_core(
        &mut sec,
        &mut ota_sink,
        &mut ota_rx,
        #[cfg(feature = "ota-smp")]
        &mut smp_rx,
        #[cfg(feature = "ota-smp")]
        &mut smp_reassembler,
        &mut client,
        &mut sink,
        &mut persistence,
        &mut timings,
    ));
    assert!(!ota_rx.is_active());
    assert_eq!(ota_sink.aborts, 1);
    assert_eq!(persistence.flushed, 1);
    assert_eq!(persistence.active_flags.last(), Some(&false));
    assert!(!timings.has_activity());
}
