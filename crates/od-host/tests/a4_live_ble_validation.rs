#![cfg(feature = "ble-btleplug")]
//! Live BLE hardware `A4` validation for locked boards (e.g. ESP32-C3 `OD-X4`
//! exercising `EspHwAes` + `sec2-ecdh` over BLE GATT).
//!
//! Run manually with:
//!   OD_LIVE_BLE_MAC=16:63:93:F6:8F:A5 \
//!     cargo test -p od-host --features ble-btleplug --test a4_live_ble_validation -- --ignored --nocapture

use std::time::{Duration, Instant};

use btleplug::api::{
    Central as _, Characteristic, Manager as _, Peripheral as _, ScanFilter, WriteType,
};
use btleplug::platform::{Manager, Peripheral};
use futures::StreamExt as _;
use od_crypto_rust::handshake::{
    encode_sec2_fragments, Sec2AuthClient, Sec2Reassembler, V1AuthClient, D2H_KEY_SLOT,
    H2D_KEY_SLOT,
};
use od_crypto_rust::sec2::ecdh::EphemeralKeyPair;
use od_crypto_rust::RandomSource;
use od_host::ble::contract::{OPENDISPLAY_CHAR_UUID_16, OPENDISPLAY_SERVICE_UUID_16};
use od_proto::config::{decode_config, FlexBuilder, FlexEnvelope, PacketReader};
use od_proto::generated::tlv_schema::SecurityConfig;
use od_proto::generated::wire_constants as wire;

struct DeterministicRng(u64);
impl RandomSource for DeterministicRng {
    type Error = ();
    fn fill_random(&mut self, dest: &mut [u8]) -> Result<(), ()> {
        for b in dest.iter_mut() {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            *b = (self.0 >> 32) as u8;
        }
        Ok(())
    }
}

fn uuid_to_16(bytes: &[u8; 16]) -> Option<u16> {
    if bytes[0..2] == [0x00, 0x00]
        && bytes[4..16]
            == [
                0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0x80, 0x5f, 0x9b, 0x34, 0xfb,
            ]
    {
        Some(u16::from_be_bytes([bytes[2], bytes[3]]))
    } else {
        None
    }
}

struct BleLink {
    periph: Peripheral,
    ch: Characteristic,
    notif: std::pin::Pin<Box<dyn futures::Stream<Item = btleplug::api::ValueNotification> + Send>>,
}

impl BleLink {
    async fn connect(adapter: &btleplug::platform::Adapter, mac: &str, max_wait: Duration) -> Self {
        let target = mac.to_ascii_uppercase();
        let deadline = Instant::now() + max_wait;
        let periph = loop {
            adapter.start_scan(ScanFilter::default()).await.ok();
            tokio::time::sleep(Duration::from_secs(2)).await;
            let peripherals = adapter.peripherals().await.unwrap();
            let mut found = None;
            for p in peripherals {
                if let Ok(Some(props)) = p.properties().await {
                    if props.address.to_string().to_ascii_uppercase() == target {
                        found = Some(p);
                        break;
                    }
                }
            }
            adapter.stop_scan().await.ok();
            if let Some(p) = found {
                if p.connect().await.is_ok() {
                    break p;
                }
            }
            assert!(
                Instant::now() < deadline,
                "timed out connecting to BLE {target}"
            );
        };
        periph.discover_services().await.unwrap();
        let ch = periph
            .characteristics()
            .into_iter()
            .find(|c| {
                uuid_to_16(c.service_uuid.as_bytes()) == Some(OPENDISPLAY_SERVICE_UUID_16)
                    && uuid_to_16(c.uuid.as_bytes()) == Some(OPENDISPLAY_CHAR_UUID_16)
            })
            .expect("OpenDisplay GATT characteristic not found");
        let mut notif = periph.notifications().await.unwrap();
        periph.subscribe(&ch).await.unwrap();
        // Drain any stale cached notification BlueZ emits immediately upon subscribe.
        while let Ok(Some(stale)) =
            tokio::time::timeout(Duration::from_millis(250), notif.next()).await
        {
            eprintln!(
                "A4-BLE [drain] stale notif uuid={} len={} hex={:02x?}",
                stale.uuid,
                stale.value.len(),
                stale.value
            );
        }
        Self { periph, ch, notif }
    }

    async fn send(&self, payload: &[u8]) {
        self.periph
            .write(&self.ch, payload, WriteType::WithoutResponse)
            .await
            .unwrap();
    }

    async fn recv(&mut self) -> Vec<u8> {
        let item = tokio::time::timeout(Duration::from_secs(15), self.notif.next())
            .await
            .expect("BLE notification timed out")
            .expect("BLE notification stream ended");
        eprintln!(
            "A4-BLE [rx] uuid={} len={} head={:02x?}",
            item.uuid,
            item.value.len(),
            &item.value[..item.value.len().min(8)]
        );
        item.value
    }

    async fn read_plain_config(&mut self) -> Vec<u8> {
        self.send(&[0x00, wire::CMD_CONFIG_READ as u8]).await;
        let first = self.recv().await;
        assert_eq!(&first[..4], &[0x00, wire::CMD_CONFIG_READ as u8, 0, 0]);
        let total = u16::from_le_bytes([first[4], first[5]]) as usize;
        let mut data = first[6..].to_vec();
        let mut idx = 1u16;
        while data.len() < total {
            let nxt = self.recv().await;
            assert_eq!(&nxt[..2], &[0x00, wire::CMD_CONFIG_READ as u8]);
            assert_eq!(u16::from_le_bytes([nxt[2], nxt[3]]), idx);
            data.extend_from_slice(&nxt[4..]);
            idx += 1;
        }
        data.truncate(total);
        data
    }

    async fn write_plain_config(&mut self, blob: &[u8]) {
        let chunk_max = wire::CONFIG_CHUNK_SIZE as usize;
        let total_len = blob.len() as u16;
        let mut off = 0usize;
        while off < blob.len() {
            let is_first = off == 0;
            let op = if is_first {
                wire::CMD_CONFIG_WRITE as u8
            } else {
                wire::CMD_CONFIG_CHUNK as u8
            };
            let take = (blob.len() - off).min(chunk_max);
            let mut frame = Vec::with_capacity(2 + 2 + take);
            frame.extend_from_slice(&[0x00, op]);
            if is_first {
                frame.extend_from_slice(&total_len.to_le_bytes());
            }
            frame.extend_from_slice(&blob[off..off + take]);
            off += take;
            self.send(&frame).await;
            let r = self.recv().await;
            assert_eq!(
                r,
                vec![0x00, op],
                "BLE config write op 0x{op:02x} failed: {r:02x?}"
            );
        }
    }

    async fn disconnect(self) {
        let _ = self.periph.unsubscribe(&self.ch).await;
        let _ = self.periph.disconnect().await;
    }
}

#[test]
#[ignore = "live BLE hardware A4 validation; run with OD_LIVE_BLE_MAC=16:63:93:F6:8F:A5"]
fn a4_live_ble_locked_board_validation() {
    let mac =
        std::env::var("OD_LIVE_BLE_MAC").expect("set OD_LIVE_BLE_MAC, e.g. 16:63:93:F6:8F:A5");
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async move {
        let manager = Manager::new().await.unwrap();
        let adapter = manager.adapters().await.unwrap().into_iter().next().unwrap();

        // 1. Unlocked baseline + backup (or resume if already locked from a prior aborted run).
        let mut link = BleLink::connect(&adapter, &mac, Duration::from_secs(30)).await;
        link.send(&[0x00, wire::CMD_FIRMWARE_VERSION as u8]).await;
        let fw = link.recv().await;
        assert_eq!(&fw[..2], &[0x00, wire::CMD_FIRMWARE_VERSION as u8]);
        eprintln!("A4-BLE [1] fw_version={:?}", String::from_utf8_lossy(&fw[5..]));

        link.send(&[0x00, wire::CMD_AUTHENTICATE as u8]).await;
        let st = link.recv().await;
        let orig_cfg = if st == vec![0x00, wire::CMD_AUTHENTICATE as u8, 0x03] {
            let cfg = link.read_plain_config().await;
            std::fs::write("/tmp/a4-ble-config-backup.bin", &cfg).unwrap();
            eprintln!("A4-BLE [1] unlocked baseline (005003), backed up {} B", cfg.len());
            cfg
        } else {
            let cfg = std::fs::read("/tmp/a4-ble-config-backup.bin")
                .expect("board is already locked; expected /tmp/a4-ble-config-backup.bin");
            eprintln!("A4-BLE [1] board already locked (0x0050 len={}); loaded {} B backup", st.len(), cfg.len());
            cfg
        };
        let already_locked = st != vec![0x00, wire::CMD_AUTHENTICATE as u8, 0x03];

        // 2. Lock config (REWRITE_ALLOWED=1, SHOW_KEY_ON_SCREEN=0, reserved[0]=2).
        let test_key = [
            0x21, 0x43, 0x65, 0x87, 0xA9, 0xCB, 0xED, 0x0F, 0xFE, 0xDC, 0xBA, 0x98, 0x76, 0x54,
            0x32, 0x10,
        ];
        let mut locked_buf = vec![0u8; orig_cfg.len() + 128];
        let locked_cfg = od_device::security::build_claimed_security_config(
            &test_key,
            60,
            &orig_cfg,
            &mut locked_buf,
        )
        .unwrap()
        .to_vec();
        let mut locked_with_rewrite = vec![0u8; locked_cfg.len() + 16];
        {
            let packets = decode_config(&locked_cfg).unwrap();
            let mut reader = PacketReader::new(packets);
            let mut b = FlexBuilder::new(&mut locked_with_rewrite).unwrap();
            while let Some(pkt) = reader.next_packet().unwrap() {
                if pkt.id == 0x27 {
                    let mut sec_bytes = pkt.body.to_vec();
                    sec_bytes[19] |= 0x01;
                    b.push_raw(0x27, &sec_bytes).unwrap();
                } else {
                    b.push_raw(pkt.id, pkt.body).unwrap();
                }
            }
            let n = b.finish().unwrap().len();
            locked_with_rewrite.truncate(n);
        }
        let env_check = FlexEnvelope::parse(&locked_with_rewrite).unwrap();
        let sec_check = env_check.tlvs().get::<SecurityConfig>().unwrap().unwrap();
        assert_eq!(sec_check.flags(), 0x01);
        assert_eq!(sec_check.reserved()[0], wire::OD_SEC27_AT_REST_SEC2 as u8);

        if !already_locked {
            eprintln!("A4-BLE [2] writing locked config ({} B) and waiting for reboot...", locked_with_rewrite.len());
            link.write_plain_config(&locked_with_rewrite).await;
            link.disconnect().await;
            tokio::time::sleep(Duration::from_secs(6)).await;
        } else {
            link.disconnect().await;
            tokio::time::sleep(Duration::from_secs(1)).await;
        }

        // 3. Reconnect locked: 0x0043 bypass, 0xFE rejection, v1 auth + encrypted config read + tamper, reconnect isolation.
        let mut link = BleLink::connect(&adapter, &mac, Duration::from_secs(30)).await;
        link.send(&[0x00, wire::CMD_FIRMWARE_VERSION as u8]).await;
        let fw_locked = link.recv().await;
        assert_eq!(&fw_locked[..2], &[0x00, wire::CMD_FIRMWARE_VERSION as u8]);

        link.send(&[0x00, wire::CMD_DIRECT_WRITE_START as u8]).await;
        let unauth = link.recv().await;
        assert_eq!(unauth, vec![
                wire::RESP_ACK as u8,
                wire::CMD_DIRECT_WRITE_START as u8,
                wire::RESP_AUTH_REQUIRED as u8,
            ]);
        eprintln!("A4-BLE [3a/3b] 0x0043 bypass + 0xFE AuthRequired verified!");

        link.send(&[0x00, wire::CMD_AUTHENTICATE as u8]).await;
        let chal = link.recv().await;
        assert_eq!(chal.len(), 23);
        let mut v1_cli = V1AuthClient::new(test_key);
        let mut step2 = [0u8; 40];
        let n2 = v1_cli.handle_challenge_with_nonce::<()>([0xB2; 16], &chal, &mut step2).unwrap();
        link.send(&step2[..n2]).await;
        let proof = link.recv().await;
        let mut v1_session = v1_cli.verify_proof::<()>(&proof).unwrap();
        eprintln!("A4-BLE [3c] live v1 0x0050 mutual auth succeeded (EspHwAes)!");

        let mut v1_backend: od_crypto_rust::RustCryptoBackend<DeterministicRng, 4> =
            od_crypto_rust::RustCryptoBackend::new(DeterministicRng(1));
        v1_backend.set_key::<()>(H2D_KEY_SLOT, v1_session.session_key).unwrap();
        let mut enc_cmd = [0u8; 64];
        let enc_n = v1_session
            .seal_command(&mut v1_backend, wire::CMD_CONFIG_READ as u16, &[], &mut enc_cmd)
            .unwrap();
        link.send(&enc_cmd[..enc_n]).await;
        let mut v1_cfg = Vec::new();
        let mut expected_total = None;
        let mut chunk_idx = 0u16;
        loop {
            let sealed = link.recv().await;
            let mut plain = [0u8; 256];
            let (rop, pn) = v1_session.open_response(&mut v1_backend, &sealed, &mut plain).unwrap();
            assert_eq!(rop, wire::CMD_CONFIG_READ as u16);
            assert_eq!(&plain[..2], &[0x00, wire::CMD_CONFIG_READ as u8]);
            assert_eq!(u16::from_le_bytes([plain[2], plain[3]]), chunk_idx);
            if chunk_idx == 0 {
                expected_total = Some(u16::from_le_bytes([plain[4], plain[5]]) as usize);
                v1_cfg.extend_from_slice(&plain[6..pn]);
            } else {
                v1_cfg.extend_from_slice(&plain[4..pn]);
            }
            chunk_idx += 1;
            if v1_cfg.len() >= expected_total.unwrap() {
                v1_cfg.truncate(expected_total.unwrap());
                break;
            }
        }
        assert_eq!(v1_cfg, locked_with_rewrite);
        eprintln!("A4-BLE [3c] v1 encrypted multi-chunk CMD_CONFIG_READ verified ({chunk_idx} chunks)!");

        // Tamper -> 0xFF.
        let mut tampered = enc_cmd[..enc_n].to_vec();
        *tampered.last_mut().unwrap() ^= 0xFF;
        link.send(&tampered).await;
        let tamper_reply = link.recv().await;
        assert_eq!(tamper_reply[0], wire::RESP_NACK as u8);
        eprintln!("A4-BLE [3d] tampered v1 ciphertext rejected with 0xFF!");

        // Reconnect isolation.
        link.disconnect().await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        let mut link = BleLink::connect(&adapter, &mac, Duration::from_secs(30)).await;
        link.send(&[0x00, wire::CMD_DIRECT_WRITE_START as u8]).await;
        let after_reconn = link.recv().await;
        assert_eq!(after_reconn, vec![
                wire::RESP_ACK as u8,
                wire::CMD_DIRECT_WRITE_START as u8,
                wire::RESP_AUTH_REQUIRED as u8,
            ]);
        eprintln!("A4-BLE [3e] reconnect isolation (OD-102) verified!");

        // 4. Read live non-zero device UID from CMD_SEC_STATUS (0x0054, A15), then run
        //    live P-256 SEC2 0x0056 mutual auth + SECTION 10 sealed multi-chunk CMD_CONFIG_READ!
        link.send(&[0x00, wire::CMD_SEC_STATUS as u8]).await;
        let status_reply = link.recv().await;
        assert_eq!(status_reply.len(), wire::OD_SEC2_STATUS_LEN as usize);
        assert_eq!(status_reply[0], wire::RESP_ACK as u8);
        assert_eq!(status_reply[1], wire::CMD_SEC_STATUS as u8);
        assert_eq!(status_reply[3], wire::OD_SEC2_STATE_CLAIMED as u8);
        let live_uid: [u8; 8] = status_reply[7..15].try_into().unwrap();
        assert_ne!(live_uid, [0u8; 8], "A15: board UID must be non-zero");

        let mut cli_rng = DeterministicRng(0x77);
        let auth_kp = EphemeralKeyPair::generate(&mut cli_rng).unwrap();
        let mut nc = [0u8; 16];
        cli_rng.fill_random(&mut nc).unwrap();
        let mut auth_cli = Sec2AuthClient::new(live_uid, &test_key, auth_kp.public_xy(), nc);
        let mut body_buf = [0u8; 96];
        let hello_len = auth_cli.encode_hello_body(100, &mut body_buf).unwrap();
        let mut frags = Vec::new();
        encode_sec2_fragments(
            wire::CMD_SEC_AUTH as u8,
            wire::OD_SEC2_AUTH_HELLO as u8,
            &body_buf[..hello_len],
            100,
            |frag| {
                frags.push(frag.to_vec());
                Ok::<(), ()>(())
            },
        )
        .unwrap();
        for f in frags {
            link.send(&f).await;
        }
        let mut reasm = Sec2Reassembler::new();
        let hello_reply = loop {
            let f = link.recv().await;
            if let Ok(Some(m)) = reasm.push(&f) {
                break m.body.to_vec();
            }
        };
        let finish_len = auth_cli
            .handle_hello_reply(&hello_reply, |peer| auth_kp.agree(peer), &mut body_buf)
            .unwrap();
        let mut ffrags = Vec::new();
        encode_sec2_fragments(
            wire::CMD_SEC_AUTH as u8,
            wire::OD_SEC2_AUTH_FINISH as u8,
            &body_buf[..finish_len],
            100,
            |frag| {
                ffrags.push(frag.to_vec());
                Ok::<(), ()>(())
            },
        )
        .unwrap();
        for f in ffrags {
            link.send(&f).await;
        }
        let mut finish_reasm = Sec2Reassembler::new();
        let finish_reply = loop {
            let f = link.recv().await;
            if let Ok(Some(m)) = finish_reasm.push(&f) {
                break m.body.to_vec();
            }
        };
        let cli_auth = auth_cli.handle_finish_reply::<()>(&finish_reply).unwrap();
        eprintln!("A4-BLE [4] LIVE P-256 SEC2 0x0056 mutual auth succeeded on ESP32-C3 silicon!");

        let seal_sec2 = |cmd_lo: u8, ctr: u32| -> Vec<u8> {
            let mut frame = Vec::new();
            frame.extend_from_slice(&[0x00, cmd_lo]);
            frame.extend_from_slice(&ctr.to_le_bytes());
            let mut empty = [];
            let mut tag = [0u8; od_proto::crypto::CRYPTO_TAG_LEN];
            od_crypto_rust::ccm_seal_in_place(
                &od_device::control::SoftwareAes128,
                &cli_auth.session_keys.k_h2d,
                &od_proto::crypto::sec2_nonce(false, ctr),
                &[wire::OD_SEC2_VERSION as u8, 0x00, cmd_lo],
                &mut empty,
                &mut tag,
            )
            .unwrap();
            frame.extend_from_slice(&tag);
            frame
        };

        let mut sec2_cli_backend: od_crypto_rust::RustCryptoBackend<DeterministicRng, 4> =
            od_crypto_rust::RustCryptoBackend::new(DeterministicRng(7));
        sec2_cli_backend
            .set_key::<()>(D2H_KEY_SLOT, cli_auth.session_keys.k_d2h)
            .unwrap();
        let mut sec2_last_ctr = 0u32;

        let read_rec = seal_sec2(wire::CMD_CONFIG_READ as u8, 1);
        link.send(&read_rec).await;
        let mut sec2_cfg = Vec::new();
        let mut sec2_total = None;
        let mut sec2_idx = 0u16;
        loop {
            let sealed = link.recv().await;
            let mut plain = [0u8; 256];
            let pn = od_proto::crypto::open_sec2_record(
                &mut sec2_cli_backend,
                D2H_KEY_SLOT,
                &sealed,
                &mut plain,
                &mut sec2_last_ctr,
            )
            .unwrap();
            assert_eq!(&plain[..2], &[0x00, wire::CMD_CONFIG_READ as u8]);
            assert_eq!(u16::from_le_bytes([plain[2], plain[3]]), sec2_idx);
            if sec2_idx == 0 {
                sec2_total = Some(u16::from_le_bytes([plain[4], plain[5]]) as usize);
                sec2_cfg.extend_from_slice(&plain[6..pn]);
            } else {
                sec2_cfg.extend_from_slice(&plain[4..pn]);
            }
            sec2_idx += 1;
            if sec2_cfg.len() >= sec2_total.unwrap() {
                sec2_cfg.truncate(sec2_total.unwrap());
                break;
            }
        }
        assert_eq!(sec2_cfg, locked_with_rewrite);
        eprintln!("A4-BLE [4] LIVE SEC2 SECTION 10 sealed multi-chunk CMD_CONFIG_READ verified ({sec2_idx} chunks, EspHwAes)!");

        // Replay counter 1 -> sealed OD_SEC_NACK_REPLAY.
        link.send(&read_rec).await;
        let replay_sealed = link.recv().await;
        let mut replay_plain = [0u8; 32];
        let rn = od_proto::crypto::open_sec2_record(
            &mut sec2_cli_backend,
            D2H_KEY_SLOT,
            &replay_sealed,
            &mut replay_plain,
            &mut sec2_last_ctr,
        )
        .unwrap();
        assert_eq!(
            &replay_plain[..rn],
            &[
                wire::RESP_NACK as u8,
                wire::CMD_CONFIG_READ as u8,
                wire::OD_SEC_NACK_REPLAY as u8,
            ]
        );
        eprintln!("A4-BLE [4] LIVE SEC2 replay rejection verified on ESP32-C3!");

        // 5. Restore original unlocked config via REWRITE_ALLOWED on a fresh connection & verify after reboot.
        link.disconnect().await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        let mut link = BleLink::connect(&adapter, &mac, Duration::from_secs(30)).await;
        eprintln!("A4-BLE [5] restoring original unlocked config ({} B)...", orig_cfg.len());
        link.write_plain_config(&orig_cfg).await;
        link.disconnect().await;
        tokio::time::sleep(Duration::from_secs(6)).await;

        let mut link = BleLink::connect(&adapter, &mac, Duration::from_secs(30)).await;
        link.send(&[0x00, wire::CMD_AUTHENTICATE as u8]).await;
        let restored_st = link.recv().await;
        assert_eq!(restored_st, vec![0x00, wire::CMD_AUTHENTICATE as u8, 0x03]);
        let restored_cfg = link.read_plain_config().await;
        assert_eq!(restored_cfg, orig_cfg);
        link.disconnect().await;
        eprintln!("A4-BLE [5] original unlocked config restored and verified byte-for-byte!");
    });
}
