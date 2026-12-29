#![cfg(feature = "central")]

use std::collections::VecDeque;

use embassy_futures::block_on;
use embassy_time::Duration;
use od_device_ble::central::{
    parse_opendisplay_advertisement, CentralError, CentralLink, CentralSession, CentralTimeouts,
    CentralUploadError, TryNotification,
};
use od_proto::config::encode_config;
use od_proto::config_read::ConfigReaderStorage;
use od_proto::direct::{DirectSecurity, TransferCapabilities};
use od_proto::direct_receiver::{
    DirectReceiveEvent, DirectReceiver, DirectReceiverConfig, NoInflater,
};
use od_proto::image_upload::{
    ImageUploadContext, ImageUploadRequest, SliceRandomAccess, SliceUploadSource,
};
use od_proto::pipe_receiver::{PipeReceiveEvent, PipeReceiver, PipeReceiverConfig};
use od_proto::upload_policy::{CompressionPolicy, UpdateKind, UploadBaseline};

#[derive(Debug, PartialEq, Eq)]
struct MockLinkError;

struct MockCentralLink {
    att_mtu: u16,
    writes: Vec<(Vec<u8>, bool)>,
    notifications: VecDeque<Option<Vec<u8>>>,
    on_write_replies: VecDeque<Vec<Option<Vec<u8>>>>,
    fail_writes: bool,
}

impl MockCentralLink {
    fn new(att_mtu: u16) -> Self {
        Self {
            att_mtu,
            writes: Vec::new(),
            notifications: VecDeque::new(),
            on_write_replies: VecDeque::new(),
            fail_writes: false,
        }
    }

    fn push_notification(&mut self, frame: Vec<u8>) {
        self.notifications.push_back(Some(frame));
    }

    fn push_disconnect(&mut self) {
        self.notifications.push_back(None);
    }
}

impl CentralLink for MockCentralLink {
    type Error = MockLinkError;

    fn att_mtu(&self) -> u16 {
        self.att_mtu
    }

    async fn write(&mut self, data: &[u8], with_response: bool) -> Result<(), Self::Error> {
        if self.fail_writes {
            return Err(MockLinkError);
        }
        self.writes.push((data.to_vec(), with_response));
        if let Some(replies) = self.on_write_replies.pop_front() {
            for r in replies {
                self.notifications.push_back(r);
            }
        }
        Ok(())
    }

    async fn next_notification(&mut self, out: &mut [u8]) -> Result<Option<usize>, Self::Error> {
        match self.notifications.pop_front() {
            Some(Some(frame)) => {
                assert!(frame.len() <= out.len());
                out[..frame.len()].copy_from_slice(&frame);
                Ok(Some(frame.len()))
            }
            Some(None) | None => Ok(None),
        }
    }
}

fn fast_timeouts() -> CentralTimeouts {
    CentralTimeouts {
        config_read: Duration::from_millis(50),
        config_read_total: Duration::from_millis(250),
        ack: Duration::from_millis(50),
        tail_probe: Duration::from_millis(20),
        inactivity: Duration::from_millis(100),
        refresh: Duration::from_millis(100),
        write: Duration::from_millis(50),
    }
}

#[test]
fn discovery_parses_service_name_and_msd_and_rejects_unrelated() {
    // AD1: Complete 16-bit Service UUID 0x2446 (LE: 0x46, 0x24)
    // AD2: Complete Local Name "OD-Tag-01"
    let mut adv = Vec::new();
    adv.extend_from_slice(&[3, 0x03, 0x46, 0x24]);
    let name = b"OD-Tag-01";
    adv.push((name.len() + 1) as u8);
    adv.push(0x09);
    adv.extend_from_slice(name);

    let tag = parse_opendisplay_advertisement(&adv).expect("should match 0x2446 service");
    assert!(tag.has_opendisplay_service);
    assert_eq!(tag.name.as_str(), "OD-Tag-01");
    assert!(tag.msd.is_none());

    // Unrelated advertisement (UUID 0x180F Battery Service)
    let other = [3, 0x03, 0x0F, 0x18, 5, 0x09, b'T', b'e', b's', b't'];
    assert!(parse_opendisplay_advertisement(&other).is_none());

    // Truncated AD structure does not panic
    let truncated = [10, 0x09, b'A', b'B'];
    assert!(parse_opendisplay_advertisement(&truncated).is_none());
}

#[test]
fn read_config_reassembles_multi_chunk_and_handles_no_config_and_disconnect() {
    // 1) Multi-chunk, out-of-order config read returns exact assembled payload bytes
    // Unknown extended record (instance 0, id 0x80, 16-byte recognizable payload)
    let packet: [u8; 20] = [
        0x00, 0x80, 16, 0, b'O', b'p', b'e', b'n', b'D', b'i', b's', b'p', b'l', b'a', b'y', b'-',
        b'1', b'2', b'3', b'4',
    ];
    let mut cfg_buf = [0u8; 64];
    let cfg_len = encode_config(&packet, &mut cfg_buf).expect("valid config with extended TLV");
    let payload = &cfg_buf[..cfg_len];
    assert!(payload.len() >= 15, "payload must span multiple chunks");
    let total_len = payload.len() as u16;

    // Split payload into 3 chunks and deliver out of order (chunk 1, chunk 2, chunk 0)
    let split1 = payload.len() / 3;
    let split2 = (payload.len() * 2) / 3;

    let mut chunk0 = vec![0x00, 0x40, 0x00, 0x00];
    chunk0.extend_from_slice(&total_len.to_le_bytes());
    chunk0.extend_from_slice(&payload[..split1]);

    let mut chunk1 = vec![0x00, 0x40, 0x01, 0x00];
    chunk1.extend_from_slice(&payload[split1..split2]);

    let mut chunk2 = vec![0x00, 0x40, 0x02, 0x00];
    chunk2.extend_from_slice(&payload[split2..]);

    let mut link = MockCentralLink::new(247);
    link.push_notification(chunk1);
    link.push_notification(chunk2);
    link.push_notification(chunk0);

    let mut session = CentralSession::new(link, fast_timeouts(), 4);
    let mut storage = ConfigReaderStorage::<512, 8>::new();
    let read_bytes =
        block_on(session.read_config(&mut storage)).expect("config read should succeed");
    assert_eq!(read_bytes, Some(payload));
    assert_eq!(session.link().writes.len(), 1);
    assert_eq!(session.link().writes[0], (vec![0x00, 0x40], true));

    // 2) NoConfig response (0x0040 with 0x0000 length)
    let mut link_empty = MockCentralLink::new(247);
    link_empty.push_notification(vec![0x00, 0x40, 0x00, 0x00, 0x00, 0x00]);
    let mut session_empty = CentralSession::new(link_empty, fast_timeouts(), 4);
    let mut storage_empty = ConfigReaderStorage::<512, 8>::new();
    let res =
        block_on(session_empty.read_config(&mut storage_empty)).expect("NoConfig is Ok(None)");
    assert_eq!(res, None);

    // 3) Disconnect mid-config
    let mut link_disc = MockCentralLink::new(247);
    link_disc.push_disconnect();
    let mut session_disc = CentralSession::new(link_disc, fast_timeouts(), 4);
    let mut storage_disc = ConfigReaderStorage::<512, 8>::new();
    let err = block_on(session_disc.read_config(&mut storage_disc)).unwrap_err();
    assert_eq!(err, CentralError::Disconnected);
}

struct RepeatingDuplicateLink {
    chunk0: Vec<u8>,
    delay: Option<Duration>,
    delivered: usize,
}

impl CentralLink for RepeatingDuplicateLink {
    type Error = MockLinkError;

    fn att_mtu(&self) -> u16 {
        247
    }

    async fn write(&mut self, _data: &[u8], _with_response: bool) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn next_notification(&mut self, out: &mut [u8]) -> Result<Option<usize>, Self::Error> {
        if let Some(d) = self.delay {
            embassy_time::Timer::after(d).await;
        }
        self.delivered += 1;
        out[..self.chunk0.len()].copy_from_slice(&self.chunk0);
        Ok(Some(self.chunk0.len()))
    }
}

#[test]
fn read_config_terminates_on_repeated_duplicate_chunks() {
    let mut cfg_buf = [0u8; 64];
    let cfg_len = encode_config(&[], &mut cfg_buf).expect("valid empty config");
    let payload = &cfg_buf[..cfg_len];
    let total_len = payload.len() as u16;

    // Incomplete chunk 0 (only first 2 bytes of payload), repeated forever
    let mut chunk0 = vec![0x00, 0x40, 0x00, 0x00];
    chunk0.extend_from_slice(&total_len.to_le_bytes());
    chunk0.extend_from_slice(&payload[..2]);

    // 1) Fast duplicate flood must terminate immediately via DuplicateLimitExceeded
    let link_fast = RepeatingDuplicateLink {
        chunk0: chunk0.clone(),
        delay: None,
        delivered: 0,
    };
    let mut session_fast = CentralSession::new(link_fast, fast_timeouts(), 4);
    let mut storage = ConfigReaderStorage::<512, 8>::new();
    let err = block_on(session_fast.read_config(&mut storage)).unwrap_err();
    assert_eq!(err, CentralError::DuplicateLimitExceeded);
    assert!(session_fast.link().delivered <= 64);

    // 2) Slow duplicate trickle (each faster than per-chunk timeout) must NOT reset
    // progress deadline and must terminate with Timeout
    let link_slow = RepeatingDuplicateLink {
        chunk0,
        delay: Some(Duration::from_millis(20)),
        delivered: 0,
    };
    let mut session_slow = CentralSession::new(link_slow, fast_timeouts(), 4);
    let mut storage_slow = ConfigReaderStorage::<512, 8>::new();
    let err_slow = block_on(session_slow.read_config(&mut storage_slow)).unwrap_err();
    assert_eq!(err_slow, CentralError::Timeout);
}

struct DirectReceiverLink {
    att_mtu: u16,
    rx: DirectReceiver,
    received: Vec<u8>,
    writes: Vec<(Vec<u8>, bool)>,
    notifications: VecDeque<Option<Vec<u8>>>,
    disconnect_after_writes: Option<usize>,
}

impl DirectReceiverLink {
    fn new(
        att_mtu: u16,
        expected_frame_bytes: u32,
        disconnect_after_writes: Option<usize>,
    ) -> Self {
        Self {
            att_mtu,
            rx: DirectReceiver::new(DirectReceiverConfig {
                panel_width: 16,
                panel_height: 20,
                expected_frame_bytes,
                supports_compression: false,
                supports_partial: false,
                is_1bpp: true,
                initial_etag: None,
            })
            .expect("valid direct receiver config"),
            received: Vec::new(),
            writes: Vec::new(),
            notifications: VecDeque::new(),
            disconnect_after_writes,
        }
    }
}

impl CentralLink for DirectReceiverLink {
    type Error = MockLinkError;

    fn att_mtu(&self) -> u16 {
        self.att_mtu
    }

    async fn write(&mut self, data: &[u8], with_response: bool) -> Result<(), Self::Error> {
        self.writes.push((data.to_vec(), with_response));
        if self.disconnect_after_writes == Some(self.writes.len()) {
            self.notifications.push_back(None);
            return Ok(());
        }
        let mut reply = [0u8; 64];
        let mut inflater = NoInflater;
        let received = &mut self.received;
        if let Ok(outcome) = self
            .rx
            .handle_frame(data, &mut inflater, &mut reply, |_off, chunk| {
                received.extend_from_slice(chunk);
                Ok::<(), ()>(())
            })
        {
            if outcome.reply_len > 0 {
                self.notifications
                    .push_back(Some(reply[..outcome.reply_len].to_vec()));
            }
            if matches!(outcome.event, DirectReceiveEvent::RefreshRequested { .. }) {
                // Simulate completed e-paper refresh confirmation (0x0073)
                self.notifications.push_back(Some(vec![0x00, 0x73]));
            }
        }
        Ok(())
    }

    async fn next_notification(&mut self, out: &mut [u8]) -> Result<Option<usize>, Self::Error> {
        match self.notifications.pop_front() {
            Some(Some(frame)) => {
                assert!(frame.len() <= out.len());
                out[..frame.len()].copy_from_slice(&frame);
                Ok(Some(frame.len()))
            }
            Some(None) | None => Ok(None),
        }
    }
}

#[test]
fn direct_upload_succeeds_on_small_mtu_and_reconnect_after_disconnect() {
    let image = [0xAAu8; 40];
    let request = ImageUploadRequest {
        kind: UpdateKind::Full,
        width: 16,
        height: 20,
        partial_rect: None,
        baseline: UploadBaseline::None,
        proposed_etag: None,
        compression: CompressionPolicy::Auto,
        uncompressed_size: image.len() as u32,
    };
    let context = ImageUploadContext::new(
        TransferCapabilities {
            supports_pipe: false,
            supports_compression: false,
            supports_partial: false,
            is_1bpp: true,
        },
        false,
        20, // Small ATT_MTU = 23 -> 20 B payload cap
        DirectSecurity::Plaintext,
        1,
    );

    let link = DirectReceiverLink::new(23, image.len() as u32, None);
    assert_eq!(link.max_payload(), 20);

    let mut session = CentralSession::new(link, fast_timeouts(), 4);
    let mut source = SliceUploadSource::new(SliceRandomAccess {
        raw: Some(&image),
        compressed: None,
    });
    let mut tx_buf = [0u8; 244];

    let completion = block_on(session.upload_image(request, context, &mut source, &mut tx_buf))
        .expect("Direct upload on small MTU should succeed");
    assert_eq!(completion.confirmed_kind, UpdateKind::Full);
    assert_eq!(session.link().received, image);
    // Verify all frames respected the 20-byte MTU cap
    assert!(session.link().writes.iter().all(|(w, _)| w.len() <= 20));

    // Disconnect during DATA must fail closed (never false success)
    let link_disc = DirectReceiverLink::new(23, image.len() as u32, Some(2));
    let mut session_disc = CentralSession::new(link_disc, fast_timeouts(), 4);
    let mut source_disc = SliceUploadSource::new(SliceRandomAccess {
        raw: Some(&image),
        compressed: None,
    });
    let err = block_on(session_disc.upload_image(request, context, &mut source_disc, &mut tx_buf))
        .unwrap_err();
    assert!(matches!(err, CentralUploadError::Upload(_)));

    // Reconnect on a fresh link reusing the same caller tx_buf completes cleanly
    let link_reconn = DirectReceiverLink::new(23, image.len() as u32, None);
    let mut session_reconn = CentralSession::new(link_reconn, fast_timeouts(), 4);
    let mut source_reconn = SliceUploadSource::new(SliceRandomAccess {
        raw: Some(&image),
        compressed: None,
    });
    let reconn_done =
        block_on(session_reconn.upload_image(request, context, &mut source_reconn, &mut tx_buf))
            .expect("reconnect upload reusing tx_buf should succeed");
    assert_eq!(reconn_done.confirmed_kind, UpdateKind::Full);
    assert_eq!(session_reconn.link().received, image);
}

struct StalledWriteLink;

impl CentralLink for StalledWriteLink {
    type Error = MockLinkError;

    fn att_mtu(&self) -> u16 {
        247
    }

    async fn write(&mut self, _data: &[u8], _with_response: bool) -> Result<(), Self::Error> {
        embassy_time::Timer::after(Duration::from_secs(5)).await;
        Ok(())
    }

    async fn next_notification(&mut self, _out: &mut [u8]) -> Result<Option<usize>, Self::Error> {
        Ok(None)
    }
}

#[test]
fn stalled_write_fails_with_write_timeout() {
    let image = [0x55u8; 40];
    let request = ImageUploadRequest {
        kind: UpdateKind::Full,
        width: 16,
        height: 20,
        partial_rect: None,
        baseline: UploadBaseline::None,
        proposed_etag: None,
        compression: CompressionPolicy::Auto,
        uncompressed_size: image.len() as u32,
    };
    let context = ImageUploadContext::new(
        TransferCapabilities {
            supports_pipe: false,
            supports_compression: false,
            supports_partial: false,
            is_1bpp: true,
        },
        false,
        244,
        DirectSecurity::Plaintext,
        2,
    );
    let mut session = CentralSession::new(StalledWriteLink, fast_timeouts(), 2);
    let mut source = SliceUploadSource::new(SliceRandomAccess {
        raw: Some(&image),
        compressed: None,
    });
    let mut tx_buf = [0u8; 244];
    let err =
        block_on(session.upload_image(request, context, &mut source, &mut tx_buf)).unwrap_err();
    assert!(matches!(err, CentralUploadError::WriteTimeout));
}

struct PipeReceiverLink {
    att_mtu: u16,
    rx: PipeReceiver,
    scratch: [u8; 256],
    received: Vec<u8>,
    writes: usize,
    drop_write_once: Option<usize>,
    notifications: VecDeque<Option<Vec<u8>>>,
}

impl PipeReceiverLink {
    fn new(att_mtu: u16, expected_frame_bytes: u32, drop_write_once: Option<usize>) -> Self {
        Self {
            att_mtu,
            rx: PipeReceiver::new(PipeReceiverConfig {
                panel_width: 24,
                panel_height: 16,
                expected_frame_bytes,
                max_window: 8,
                max_ack_every: 2,
                max_frame: 20,
                supports_compression: false,
                supports_partial: false,
                supports_selective_repeat: true,
                is_1bpp: true,
                initial_etag: None,
            })
            .expect("valid pipe receiver config"),
            scratch: [0u8; 256],
            received: Vec::new(),
            writes: 0,
            drop_write_once,
            notifications: VecDeque::new(),
        }
    }
}

impl CentralLink for PipeReceiverLink {
    type Error = MockLinkError;

    fn att_mtu(&self) -> u16 {
        self.att_mtu
    }

    async fn write(&mut self, data: &[u8], _with_response: bool) -> Result<(), Self::Error> {
        self.writes += 1;
        if self.drop_write_once == Some(self.writes) {
            // Drop one DATA packet on the wire to exercise SACK / ACK-timeout retry
            self.drop_write_once = None;
            return Ok(());
        }
        let mut reply = [0u8; 64];
        let mut inflater = NoInflater;
        let received = &mut self.received;
        if let Ok(outcome) = self.rx.handle_frame(
            data,
            &mut inflater,
            &mut self.scratch,
            &mut reply,
            |_off, chunk| {
                received.extend_from_slice(chunk);
                Ok::<(), ()>(())
            },
        ) {
            if outcome.reply_len > 0 {
                self.notifications
                    .push_back(Some(reply[..outcome.reply_len].to_vec()));
            }
            if matches!(outcome.event, PipeReceiveEvent::RefreshRequested { .. })
                || self.received.len() == 48
            {
                self.notifications.push_back(Some(vec![0x00, 0x73]));
            }
        }
        Ok(())
    }

    async fn next_notification(&mut self, out: &mut [u8]) -> Result<Option<usize>, Self::Error> {
        match self.notifications.pop_front() {
            Some(Some(frame)) => {
                assert!(frame.len() <= out.len());
                out[..frame.len()].copy_from_slice(&frame);
                Ok(Some(frame.len()))
            }
            Some(None) => Ok(None),
            None => {
                // No immediate notification: yield until caller's ACK/phase timeout fires
                embassy_time::Timer::after(Duration::from_secs(5)).await;
                Ok(None)
            }
        }
    }

    fn try_next_notification(&mut self, out: &mut [u8]) -> Result<TryNotification, Self::Error> {
        match self.notifications.pop_front() {
            Some(Some(frame)) => {
                assert!(frame.len() <= out.len());
                out[..frame.len()].copy_from_slice(&frame);
                Ok(TryNotification::Message(frame.len()))
            }
            Some(None) => Ok(TryNotification::Disconnected),
            None => Ok(TryNotification::Empty),
        }
    }
}

#[test]
fn pipe_upload_recovers_dropped_packet_via_sack_and_completes_refresh() {
    let image: Vec<u8> = (0u8..48).collect();
    let request = ImageUploadRequest {
        kind: UpdateKind::Full,
        width: 24,
        height: 16,
        partial_rect: None,
        baseline: UploadBaseline::None,
        proposed_etag: None,
        compression: CompressionPolicy::Auto,
        uncompressed_size: image.len() as u32,
    };
    let context = ImageUploadContext::new(
        TransferCapabilities {
            supports_pipe: true,
            supports_compression: false,
            supports_partial: false,
            is_1bpp: true,
        },
        false,
        20, // Small ATT_MTU = 23 -> forces multiple Pipe frames
        DirectSecurity::Plaintext,
        4,
    );

    // Drop the 2nd write (first DATA packet) to force SACK / ACK-timeout retransmit
    let link = PipeReceiverLink::new(23, image.len() as u32, Some(2));
    let mut session = CentralSession::new(link, fast_timeouts(), 4);
    let mut source = SliceUploadSource::new(SliceRandomAccess {
        raw: Some(&image),
        compressed: None,
    });
    let mut tx_buf = [0u8; 244];

    let completion = block_on(session.upload_image(request, context, &mut source, &mut tx_buf))
        .expect("Pipe upload should recover dropped packet and complete");
    assert_eq!(completion.confirmed_kind, UpdateKind::Full);
    assert_eq!(session.link().received, image);
}

#[test]
fn read_config_reassembles_max_4000_byte_42_chunk_burst() {
    // A max 4,000-byte OpenDisplay config spans 42 notifications:
    // chunk 0 carries 94 payload bytes (after 6-byte header), chunks 1..=41 carry up to 96 bytes.
    const FIRST_CHUNK_BYTES: usize = 94;
    const NEXT_CHUNK_BYTES: usize = 96;
    const MAX_CONFIG_BYTES: usize = 4_000;

    // Build a valid config blob close to 4,000 bytes using extended unknown TLV records
    // so ConfigReader's CRC/envelope validation passes on the full 42-chunk burst.
    let mut records = Vec::new();
    let mut seq = 0u8;
    // Overhead: 4-byte config header (len+crc) + 12 bytes max padding; each extended TLV is 4 + 240 = 244 B.
    // 16 * 244 = 3,904 B + 4 B header + 1 * 92 B (4 + 88) = 4,000 B exact!
    for _ in 0..16 {
        records.push(seq); // instance
        records.push(0x80); // unknown extended TLV id
        records.extend_from_slice(&240u16.to_le_bytes());
        records.extend((0..240).map(|i| seq.wrapping_add(i as u8)));
        seq = seq.wrapping_add(1);
    }
    // Final TLV to hit exactly 4,000 bytes including the 5-byte config envelope (3 B header + 2 B CRC).
    let rem_payload = (MAX_CONFIG_BYTES - 5) - records.len() - 4;
    records.push(seq);
    records.push(0x80);
    records.extend_from_slice(&(rem_payload as u16).to_le_bytes());
    records.extend((0..rem_payload).map(|i| 0xA5u8 ^ (i as u8)));

    let mut cfg_buf = [0u8; MAX_CONFIG_BYTES];
    let cfg_len = encode_config(&records, &mut cfg_buf).expect("4000 B config should encode");
    assert_eq!(cfg_len, MAX_CONFIG_BYTES);
    let payload = &cfg_buf[..cfg_len];

    let mut link = MockCentralLink::new(247);
    let total_len = payload.len() as u16;
    let mut offset = 0usize;
    let mut chunk_num = 0u16;
    while offset < payload.len() {
        let take = if chunk_num == 0 {
            FIRST_CHUNK_BYTES.min(payload.len() - offset)
        } else {
            NEXT_CHUNK_BYTES.min(payload.len() - offset)
        };
        let mut frame = Vec::with_capacity(6 + take);
        frame.extend_from_slice(&[0x00, 0x40]);
        frame.extend_from_slice(&chunk_num.to_le_bytes());
        if chunk_num == 0 {
            frame.extend_from_slice(&total_len.to_le_bytes());
        }
        frame.extend_from_slice(&payload[offset..offset + take]);
        link.push_notification(frame);
        offset += take;
        chunk_num += 1;
    }
    assert_eq!(chunk_num, 42, "4,000-byte config must be 42 chunks");

    let mut session = CentralSession::new(link, fast_timeouts(), 4);
    let mut storage = ConfigReaderStorage::<4096, 48>::new();
    let read_bytes = block_on(session.read_config(&mut storage))
        .expect("42-chunk 4,000-byte config read should succeed");
    assert_eq!(read_bytes, Some(payload));
}

#[test]
fn trouble_central_queues_have_capacity_for_42_chunk_config_burst() {
    use od_device_ble::central::{CentralPacketPool, MIN_CENTRAL_PACKET_POOL_SIZE};
    use trouble_host::PacketPool;

    const {
        assert!(trouble_host::config::L2CAP_RX_QUEUE_SIZE >= 64);
        assert!(trouble_host::config::GATT_CLIENT_NOTIFICATION_QUEUE_SIZE >= 64);
        assert!(MIN_CENTRAL_PACKET_POOL_SIZE >= 64);
    }

    assert_eq!(CentralPacketPool::capacity(), MIN_CENTRAL_PACKET_POOL_SIZE);
    assert_eq!(CentralPacketPool::MTU, 251);

    // Allocate all 64 packets simultaneously, stamp distinct bytes, verify 65th is None,
    // then verify drop releases slots cleanly.
    let mut held = Vec::with_capacity(MIN_CENTRAL_PACKET_POOL_SIZE);
    for i in 0..MIN_CENTRAL_PACKET_POOL_SIZE {
        let mut pkt = CentralPacketPool::allocate().expect("slot should be available");
        pkt.as_mut()[0] = i as u8;
        held.push(pkt);
    }
    assert!(
        CentralPacketPool::allocate().is_none(),
        "65th simultaneous allocation must return None"
    );
    for (i, pkt) in held.iter().enumerate() {
        assert_eq!(pkt.as_ref()[0], i as u8);
    }
    drop(held);
    assert!(CentralPacketPool::allocate().is_some());
}

#[test]
fn central_pool_reservation_blocks_oversubscribed_concurrent_links_and_releases_on_drop() {
    use od_device_ble::central::trouble_adapter::{
        CentralPacketPool, CentralPoolReservation, TroubleCentralError,
        MIN_CENTRAL_PACKET_POOL_SIZE,
    };

    // Undersized 32-slot pool is rejected even for the first link.
    let err_small = CentralPoolReservation::try_acquire::<()>(32).unwrap_err();
    assert!(matches!(
        err_small,
        TroubleCentralError::PacketPoolTooSmall { cap: 32, min: 64 }
    ));

    // First link on the global 64-slot CentralPacketPool succeeds.
    let first = CentralPoolReservation::try_acquire_for_pool::<CentralPacketPool, ()>()
        .expect("1st link fits in 64-slot pool");

    // Second concurrent link on the same 64-slot pool is rejected (needs 128 slots).
    let err_second =
        CentralPoolReservation::try_acquire_for_pool::<CentralPacketPool, ()>().unwrap_err();
    assert!(matches!(
        err_second,
        TroubleCentralError::PacketPoolTooSmall { cap: 64, min: 128 }
    ));

    // Once the first reservation drops, a new reservation on the 64-slot pool succeeds.
    drop(first);
    let reopened = CentralPoolReservation::try_acquire_for_pool::<CentralPacketPool, ()>()
        .expect("slot budget released on drop");
    drop(reopened);

    // A 128-slot pool admits two concurrent links and rejects the third.
    let cap_128 = 2 * MIN_CENTRAL_PACKET_POOL_SIZE;
    let a = CentralPoolReservation::try_acquire::<()>(cap_128).expect("1st of 2");
    let b = CentralPoolReservation::try_acquire::<()>(cap_128).expect("2nd of 2");
    let err_third = CentralPoolReservation::try_acquire::<()>(cap_128).unwrap_err();
    assert!(matches!(
        err_third,
        TroubleCentralError::PacketPoolTooSmall { cap: 128, min: 192 }
    ));
    drop(a);
    drop(b);
}
