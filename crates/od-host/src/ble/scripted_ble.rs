//! Reusable scripted BLE traces and adapter harness independent of `btleplug`.

use std::collections::VecDeque;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use od_crypto_rust::handshake::{
    encode_sec2_fragments, Sec2AuthDevice, Sec2Reassembler, SEC2_MAX_BODY_LEN,
};
use od_crypto_rust::sec2::ecdh::EphemeralKeyPair;
use od_crypto_rust::{ccm_open_in_place, ccm_seal_in_place, RandomSource, SoftwareAes128};
use od_proto::command::{Command, CommandDecoder};
use od_proto::crypto::{
    is_always_plaintext_opcode, open_sec2_h2d_with, seal_sec2_d2h_with, CRYPTO_KEY_LEN,
};
use od_proto::direct::TransferCapabilities;
use od_proto::direct_receiver::{DirectReceiveEvent, DirectReceiver, DirectReceiverConfig};
use od_proto::generated::wire_constants as wire;
use od_proto::inflate::BoundedZlibInflater;
use od_proto::pipe_receiver::{PipeReceiveEvent, PipeReceiver, PipeReceiverConfig};

use crate::coordinator::types::{
    ConnectFailureKind, ConnectionGeneration, ConnectionHandle, CoordinatorEffect,
    CoordinatorEvent, DeviceId, RouteId,
};
use crate::update::AsyncTransport;

use super::contract::{
    discover_opendisplay_characteristic, BleAdapterSession, BleCharacteristicCandidate,
    BleCharacteristicProps, BleConnectionId, BleMtuLimits, BleWriteMode, OPENDISPLAY_CHAR_UUID_16,
    OPENDISPLAY_SERVICE_UUID_16,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BleFaultScript {
    None,
    /// Emits protocol ACK notification BEFORE local GATT write completion.
    NotifyBeforeWriteComplete,
    /// Drops the connection cleanly at the Nth image write.
    DisconnectOnWrite(usize),
    /// Completes the local GATT write at/after the Nth image write while withholding
    /// remote protocol ACKs/notifications (simulating a stalled tag mid-upload).
    StallAfterImageWrites(usize),
    /// Rejects subscription on connect.
    FailSubscribe,
}

struct ScriptedBleRng(u64);

impl RandomSource for ScriptedBleRng {
    type Error = &'static str;

    fn fill_random(&mut self, dest: &mut [u8]) -> Result<(), Self::Error> {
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

struct ScriptedBleSec2Config {
    uid: [u8; 8],
    claimed_key: Option<[u8; CRYPTO_KEY_LEN]>,
}

struct ScriptedBleSec2Session {
    k_h2d: [u8; CRYPTO_KEY_LEN],
    k_d2h: [u8; CRYPTO_KEY_LEN],
    last_h2d_ctr: u32,
    d2h_ctr: u32,
}

struct ScriptedBleState {
    next_conn: u64,
    panel_width: u16,
    panel_height: u16,
    expected_frame_bytes: u32,
    caps: TransferCapabilities,
    mtu_limits: BleMtuLimits,
    props: BleCharacteristicProps,
    supports_ordered_drain: bool,
    fault: BleFaultScript,
    total_writes: usize,
    image_writes: usize,
    max_observed_write_len: usize,
    sec2_cfg: Option<ScriptedBleSec2Config>,
    sec2_reasm: Sec2Reassembler,
    sec2_auth_dev: Option<Sec2AuthDevice>,
    sec2_live: Option<ScriptedBleSec2Session>,
    rng: ScriptedBleRng,
    session: Option<(
        DeviceId,
        RouteId,
        ConnectionHandle,
        ConnectionGeneration,
        BleAdapterSession,
    )>,
    inflater: Option<Box<BoundedZlibInflater>>,
    direct_rx: DirectReceiver,
    pipe_rx: PipeReceiver,
    pipe_reorder: Vec<u8>,
    staging_bytes: Vec<u8>,
    delivered_bytes: Vec<u8>,
    events: VecDeque<CoordinatorEvent>,
    waker: Option<Waker>,
}

/// Deterministic scripted BLE [`AsyncTransport`] exercising [`BleAdapterSession`]
/// without requiring a physical radio or `btleplug`.
#[derive(Clone)]
pub struct ScriptedBleTransport {
    state: Arc<Mutex<ScriptedBleState>>,
}

impl ScriptedBleTransport {
    pub fn new(
        panel_width: u16,
        panel_height: u16,
        expected_frame_bytes: u32,
        caps: TransferCapabilities,
        mtu_limits: BleMtuLimits,
        fault: BleFaultScript,
    ) -> Self {
        let direct_rx = DirectReceiver::new(DirectReceiverConfig {
            panel_width,
            panel_height,
            expected_frame_bytes,
            supports_compression: caps.supports_compression,
            supports_partial: caps.supports_partial,
            is_1bpp: caps.is_1bpp,
            initial_etag: None,
        })
        .expect("valid DirectReceiverConfig");
        let pipe_rx = PipeReceiver::new(PipeReceiverConfig {
            panel_width,
            panel_height,
            expected_frame_bytes,
            max_window: 8,
            max_ack_every: 1,
            max_frame: u16::try_from(mtu_limits.max_write_nr_value).unwrap_or(244),
            supports_selective_repeat: true,
            supports_compression: caps.supports_compression,
            supports_partial: caps.supports_partial,
            is_1bpp: caps.is_1bpp,
            initial_etag: None,
        })
        .expect("valid PipeReceiverConfig");
        Self {
            state: Arc::new(Mutex::new(ScriptedBleState {
                next_conn: 1,
                panel_width,
                panel_height,
                expected_frame_bytes,
                caps,
                mtu_limits,
                props: BleCharacteristicProps {
                    write: true,
                    write_without_response: true,
                    notify: true,
                },
                supports_ordered_drain: false,
                fault,
                total_writes: 0,
                image_writes: 0,
                max_observed_write_len: 0,
                sec2_cfg: None,
                sec2_reasm: Sec2Reassembler::new(),
                sec2_auth_dev: None,
                sec2_live: None,
                rng: ScriptedBleRng(0x9E37_79B9_7F4A_7C15),
                session: None,
                inflater: Some(Box::new(BoundedZlibInflater::new())),
                direct_rx,
                pipe_rx,
                pipe_reorder: vec![0u8; 8 * 512],
                staging_bytes: Vec::new(),
                delivered_bytes: Vec::new(),
                events: VecDeque::new(),
                waker: None,
            })),
        }
    }

    /// Configures SEC2 (`0x0054` / `0x0056` + SECTION 10 record sealing) on this
    /// scripted BLE peer (`claimed_key == None` simulates an open/unclaimed peer).
    #[must_use]
    pub fn with_sec2_security(
        self,
        uid: [u8; 8],
        claimed_key: Option<[u8; CRYPTO_KEY_LEN]>,
    ) -> Self {
        self.state.lock().unwrap().sec2_cfg = Some(ScriptedBleSec2Config { uid, claimed_key });
        self
    }

    /// Dynamically updates negotiated BLE MTU limits across future and currently
    /// connected GATT sessions (`OD-165`).
    pub fn set_mtu_limits(&self, mtu_limits: BleMtuLimits) {
        let mut st = self.state.lock().unwrap();
        st.mtu_limits = mtu_limits;
        if let Some((_, _, _, _, sess)) = st.session.as_mut() {
            sess.recompute_mtu(
                mtu_limits.negotiated_att_mtu,
                Some(mtu_limits.max_write_value),
                Some(mtu_limits.max_write_nr_value),
            );
        }
        st.pipe_rx = PipeReceiver::new(PipeReceiverConfig {
            panel_width: st.panel_width,
            panel_height: st.panel_height,
            expected_frame_bytes: st.expected_frame_bytes,
            max_window: 8,
            max_ack_every: 1,
            max_frame: u16::try_from(mtu_limits.max_write_nr_value).unwrap_or(244),
            supports_selective_repeat: true,
            supports_compression: st.caps.supports_compression,
            supports_partial: st.caps.supports_partial,
            is_1bpp: st.caps.is_1bpp,
            initial_etag: None,
        })
        .expect("valid PipeReceiverConfig");
    }

    /// Returns the largest wire frame length passed into [`BleAdapterSession::begin_write`].
    pub fn max_observed_write_len(&self) -> usize {
        self.state.lock().unwrap().max_observed_write_len
    }

    /// Resets the observed wire write-length watermark and delivered byte buffer.
    pub fn reset_observed_writes(&self) {
        let mut st = self.state.lock().unwrap();
        st.max_observed_write_len = 0;
        st.image_writes = 0;
        st.staging_bytes.clear();
        st.delivered_bytes.clear();
    }

    pub fn observed_image_writes(&self) -> usize {
        self.state.lock().unwrap().image_writes
    }

    /// Injects an unsolicited or delayed [`CoordinatorEvent`] (e.g. a stale reply
    /// from a retired connection generation) to verify adapter/coordinator isolation.
    pub fn inject_event(&self, event: CoordinatorEvent) {
        let mut st = self.state.lock().unwrap();
        st.events.push_back(event);
        if let Some(w) = st.waker.take() {
            w.wake();
        }
    }

    pub fn delivered_bytes(&self) -> Vec<u8> {
        self.state.lock().unwrap().delivered_bytes.clone()
    }

    pub fn set_fault(&self, fault: BleFaultScript) {
        self.state.lock().unwrap().fault = fault;
    }
}

impl AsyncTransport for ScriptedBleTransport {
    async fn dispatch(&mut self, effects: Vec<CoordinatorEffect>, _now_ms: u64) {
        let mut st = self.state.lock().unwrap();
        for eff in effects {
            match eff {
                CoordinatorEffect::Connect {
                    device_id,
                    route_id,
                    generation,
                    ..
                } => {
                    let cand = [BleCharacteristicCandidate {
                        service_uuid_16: OPENDISPLAY_SERVICE_UUID_16,
                        char_uuid_16: OPENDISPLAY_CHAR_UUID_16,
                        props: st.props,
                    }];
                    let disc = match discover_opendisplay_characteristic(&cand) {
                        Ok(d) => d,
                        Err(e) => {
                            st.events.push_back(CoordinatorEvent::ConnectFailed {
                                device_id,
                                route_id,
                                generation,
                                kind: ConnectFailureKind::Transport,
                                reason: e.to_string(),
                            });
                            continue;
                        }
                    };
                    let conn_id = BleConnectionId(st.next_conn);
                    st.next_conn += 1;
                    let mut sess = BleAdapterSession::new(
                        conn_id,
                        disc,
                        st.mtu_limits,
                        st.supports_ordered_drain,
                        4,
                    );
                    let _ = sess.install_listener();
                    let sub_res = if matches!(st.fault, BleFaultScript::FailSubscribe) {
                        Err("gatt subscribe refused".into())
                    } else {
                        Ok(())
                    };
                    if let Err(e) = sess.finish_subscribe(sub_res) {
                        st.events.push_back(CoordinatorEvent::ConnectFailed {
                            device_id,
                            route_id,
                            generation,
                            kind: ConnectFailureKind::Transport,
                            reason: e.to_string(),
                        });
                        continue;
                    }
                    let handle = ConnectionHandle(conn_id.0);
                    st.sec2_reasm.reset();
                    st.sec2_auth_dev = None;
                    st.sec2_live = None;
                    st.session = Some((device_id, route_id, handle, generation, sess));
                    st.events.push_back(CoordinatorEvent::Connected {
                        device_id,
                        route_id,
                        handle,
                        generation,
                    });
                }
                CoordinatorEffect::Disconnect {
                    device_id,
                    handle,
                    generation,
                } => {
                    if let Some((_, _, h, g, mut sess)) = st.session.take() {
                        if g == generation {
                            let _ = sess.retire("disconnected");
                            st.direct_rx.reset();
                            st.pipe_rx.reset();
                            if let Some(inf) = st.inflater.as_mut() {
                                **inf = BoundedZlibInflater::new();
                            }
                            st.staging_bytes.clear();
                            st.sec2_reasm.reset();
                            st.sec2_auth_dev = None;
                            st.sec2_live = None;
                            st.events.push_back(CoordinatorEvent::Disconnected {
                                device_id,
                                handle: h,
                                generation,
                            });
                        } else {
                            st.events.push_back(CoordinatorEvent::Disconnected {
                                device_id,
                                handle,
                                generation,
                            });
                        }
                    }
                }
                CoordinatorEffect::CancelConnect { .. } => {
                    if let Some((_, _, _, _, mut sess)) = st.session.take() {
                        let _ = sess.retire("connect cancelled");
                    }
                }
                CoordinatorEffect::Transmit {
                    device_id,
                    handle,
                    generation,
                    write_id,
                    frame,
                    ..
                } => {
                    st.total_writes += 1;
                    if let BleFaultScript::DisconnectOnWrite(target) = st.fault {
                        if st.total_writes == target {
                            if let Some((_, _, _, _, mut sess)) = st.session.take() {
                                let _ = sess.retire("injected disconnect");
                            }
                            st.direct_rx.reset();
                            st.pipe_rx.reset();
                            if let Some(inf) = st.inflater.as_mut() {
                                **inf = BoundedZlibInflater::new();
                            }
                            st.staging_bytes.clear();
                            st.events.push_back(CoordinatorEvent::WriteFailed {
                                device_id,
                                handle,
                                generation,
                                write_id,
                                reason: "disconnected during write".into(),
                            });
                            st.events.push_back(CoordinatorEvent::Disconnected {
                                device_id,
                                handle,
                                generation,
                            });
                            continue;
                        }
                    }

                    let notify_first =
                        matches!(st.fault, BleFaultScript::NotifyBeforeWriteComplete);
                    let mode =
                        if frame.len() >= 2 && u32::from(frame[1]) == wire::CMD_PIPE_WRITE_DATA {
                            BleWriteMode::WithoutResponse
                        } else {
                            BleWriteMode::WithResponse
                        };
                    st.max_observed_write_len = st.max_observed_write_len.max(frame.len());

                    enum WriteAttempt {
                        NoSession,
                        StaleSession,
                        Ok(BleConnectionId, crate::ble::BleWriteToken),
                        Err(String),
                    }
                    let attempt = match st.session.as_mut() {
                        None => WriteAttempt::NoSession,
                        Some((_, _, h, g, _)) if *h != handle || *g != generation => {
                            WriteAttempt::StaleSession
                        }
                        Some((_, _, _, _, sess)) => match sess.begin_write(mode, &frame) {
                            Ok(tok) => {
                                let cid = sess.connection_id();
                                if !notify_first {
                                    let _ = sess.on_write_completed(cid, tok);
                                }
                                WriteAttempt::Ok(cid, tok)
                            }
                            Err(e) => WriteAttempt::Err(e.to_string()),
                        },
                    };
                    let (cid, tok) = match attempt {
                        WriteAttempt::NoSession => {
                            st.events.push_back(CoordinatorEvent::WriteFailed {
                                device_id,
                                handle,
                                generation,
                                write_id,
                                reason: "no active ble session".into(),
                            });
                            continue;
                        }
                        WriteAttempt::StaleSession => continue,
                        WriteAttempt::Err(reason) => {
                            st.events.push_back(CoordinatorEvent::WriteFailed {
                                device_id,
                                handle,
                                generation,
                                write_id,
                                reason,
                            });
                            continue;
                        }
                        WriteAttempt::Ok(cid, tok) => {
                            if !notify_first {
                                st.events.push_back(CoordinatorEvent::WriteCompleted {
                                    device_id,
                                    handle,
                                    generation,
                                    write_id,
                                });
                            }
                            (cid, tok)
                        }
                    };

                    // Unwrap SEC2 H->D record when an active SEC2 session is installed.
                    let plain_frame: Vec<u8> = if frame.len() >= 2 {
                        let opcode = u16::from_be_bytes([frame[0], frame[1]]);
                        if !is_always_plaintext_opcode(opcode) {
                            if let Some(live) = st.sec2_live.as_mut() {
                                let mut plain_buf = vec![0u8; frame.len()];
                                let k_h2d = live.k_h2d;
                                match open_sec2_h2d_with(
                                    &frame,
                                    &mut plain_buf,
                                    &mut live.last_h2d_ctr,
                                    |n, aad, buf, tag| {
                                        ccm_open_in_place(&SoftwareAes128, &k_h2d, n, aad, buf, tag)
                                    },
                                ) {
                                    Ok(len) => {
                                        plain_buf.truncate(len);
                                        plain_buf
                                    }
                                    Err(_) => continue,
                                }
                            } else {
                                frame.clone()
                            }
                        } else {
                            frame.clone()
                        }
                    } else {
                        frame.clone()
                    };

                    let emit_ble_reply =
                        |st: &mut ScriptedBleState, plain_reply: &[u8], allow_seal: bool| {
                            let wire_reply = if allow_seal {
                                if let Some(live) = st.sec2_live.as_mut() {
                                    let mut sealed = vec![
                                        0u8;
                                        plain_reply.len()
                                            + (wire::OD_SEC2_SEALED_OVERHEAD_D2H
                                                as usize)
                                    ];
                                    let k_d2h = live.k_d2h;
                                    match seal_sec2_d2h_with(
                                        plain_reply,
                                        &mut sealed,
                                        &mut live.d2h_ctr,
                                        |n, aad, buf, tag| {
                                            ccm_seal_in_place(
                                                &SoftwareAes128,
                                                &k_d2h,
                                                n,
                                                aad,
                                                buf,
                                                tag,
                                            )
                                        },
                                    ) {
                                        Ok(len) => {
                                            sealed.truncate(len);
                                            sealed
                                        }
                                        Err(_) => return,
                                    }
                                } else {
                                    plain_reply.to_vec()
                                }
                            } else {
                                plain_reply.to_vec()
                            };
                            if let Some((_, _, _, _, sess)) = st.session.as_mut() {
                                let _ = sess.on_notification(cid, wire_reply.clone());
                            }
                            st.events.push_back(CoordinatorEvent::Notification {
                                device_id,
                                handle,
                                generation,
                                frame: wire_reply,
                            });
                        };

                    let op = plain_frame.get(1).copied().map(u32::from).unwrap_or(0);
                    let is_image_op = matches!(
                        op,
                        wire::CMD_DIRECT_WRITE_START
                            | wire::CMD_DRIVE_WRITE_START
                            | wire::CMD_PARTIAL_WRITE_START
                            | wire::CMD_DIRECT_WRITE_DATA
                            | wire::CMD_DIRECT_WRITE_END
                            | wire::CMD_PIPE_WRITE_START
                            | wire::CMD_PIPE_WRITE_DATA
                            | wire::CMD_PIPE_WRITE_END
                    );
                    if is_image_op {
                        st.image_writes += 1;
                        if let BleFaultScript::StallAfterImageWrites(limit) = st.fault {
                            if st.image_writes >= limit {
                                if notify_first {
                                    if let Some((_, _, _, _, sess)) = st.session.as_mut() {
                                        let _ = sess.on_write_completed(cid, tok);
                                    }
                                    st.events.push_back(CoordinatorEvent::WriteCompleted {
                                        device_id,
                                        handle,
                                        generation,
                                        write_id,
                                    });
                                }
                                continue;
                            }
                        }
                    }
                    if matches!(
                        op,
                        wire::CMD_DIRECT_WRITE_START
                            | wire::CMD_DRIVE_WRITE_START
                            | wire::CMD_PARTIAL_WRITE_START
                            | wire::CMD_PIPE_WRITE_START
                    ) {
                        st.staging_bytes.clear();
                    }
                    let mut reply = [0u8; 64];
                    let mut sink = Vec::new();
                    if op == wire::CMD_READ_IDENT {
                        let displays = [od_proto::identity::DisplayIdentity {
                            panel_ic_type: 0,
                            pixel_width: st.panel_width,
                            pixel_height: st.panel_height,
                            color_scheme: if st.caps.is_1bpp {
                                wire::OD_COLOR_SCHEME_MONO as u8
                            } else {
                                wire::OD_COLOR_SCHEME_BWR as u8
                            },
                        }];
                        if let Ok(ident) = od_proto::identity::DeviceIdentity::new(
                            1,
                            od_proto::identity::FirmwareTarget::Nrf52840,
                            &displays,
                            None,
                        ) {
                            let mut id_buf = [0u8; 64];
                            if let Ok(n) = od_proto::response::ResponseEncoder::encode_read_ident(
                                &ident,
                                &mut id_buf,
                            ) {
                                emit_ble_reply(&mut st, &id_buf[..n], true);
                            }
                        }
                    } else if op == wire::CMD_CONFIG_READ {
                        let mut flex_buf = [0u8; 128];
                        let panel_width = st.panel_width;
                        let panel_height = st.panel_height;
                        let caps = st.caps;
                        if let Ok(mut builder) = od_proto::config::FlexBuilder::new(&mut flex_buf) {
                            let mut d = od_proto::generated::tlv_schema::DisplayConfig::zeroed();
                            d.set_instance_number(0);
                            d.set_pixel_width(panel_width);
                            d.set_pixel_height(panel_height);
                            d.set_color_scheme(if caps.is_1bpp {
                                wire::OD_COLOR_SCHEME_MONO as u8
                            } else {
                                wire::OD_COLOR_SCHEME_BWR as u8
                            });
                            d.set_partial_update_support(u8::from(caps.supports_partial));
                            let mut tx_modes = 0u8;
                            if caps.supports_pipe {
                                tx_modes |= wire::OD_TRANSMISSION_MODE_PIPE_WRITE as u8;
                            }
                            if caps.supports_compression {
                                tx_modes |=
                                    wire::OD_TRANSMISSION_MODE_STREAMING_DECOMPRESSION as u8;
                            }
                            d.set_transmission_modes(tx_modes);
                            if builder.push(&d).is_ok() {
                                if let Ok(flex_bytes) = builder.finish() {
                                    let mut chunk0 = vec![
                                        wire::RESP_ACK as u8,
                                        wire::CMD_CONFIG_READ as u8,
                                        0,
                                        0,
                                    ];
                                    chunk0.extend_from_slice(
                                        &(flex_bytes.len() as u16).to_le_bytes(),
                                    );
                                    chunk0.extend_from_slice(flex_bytes);
                                    emit_ble_reply(&mut st, &chunk0, true);
                                }
                            }
                        }
                    } else if op == wire::CMD_SEC_STATUS {
                        if let Some(cfg) = st.sec2_cfg.as_ref() {
                            let mut status = [0u8; wire::OD_SEC2_STATUS_LEN as usize];
                            status[0] = wire::RESP_ACK as u8;
                            status[1] = wire::CMD_SEC_STATUS as u8;
                            status[2] = wire::OD_SEC2_VERSION as u8;
                            status[3] = if cfg.claimed_key.is_some() {
                                wire::OD_SEC2_STATE_CLAIMED as u8
                            } else {
                                wire::OD_SEC2_STATE_UNCLAIMED as u8
                            };
                            status[7..15].copy_from_slice(&cfg.uid);
                            status[15] = 5;
                            emit_ble_reply(&mut st, &status, false);
                        } else {
                            emit_ble_reply(
                                &mut st,
                                &[wire::RESP_NACK as u8, wire::CMD_SEC_STATUS as u8],
                                false,
                            );
                        }
                    } else if op == wire::CMD_SEC_AUTH {
                        let frag_cap = st.mtu_limits.max_write_value.max(20);
                        let Some(cfg_info) = st
                            .sec2_cfg
                            .as_ref()
                            .and_then(|c| c.claimed_key.map(|k| (c.uid, k)))
                        else {
                            emit_ble_reply(
                                &mut st,
                                &[wire::RESP_NACK as u8, wire::CMD_SEC_AUTH as u8, 0x01],
                                false,
                            );
                            continue;
                        };
                        let msg_opt = match st.sec2_reasm.push(&plain_frame) {
                            Ok(Some(msg)) => Some((msg.sub_op, msg.body.to_vec())),
                            Ok(None) => None,
                            Err(_) => {
                                emit_ble_reply(
                                    &mut st,
                                    &[wire::RESP_NACK as u8, wire::CMD_SEC_AUTH as u8, 0x02],
                                    false,
                                );
                                None
                            }
                        };
                        if let Some((sub_op, body)) = msg_opt {
                            if u32::from(sub_op) == wire::OD_SEC2_AUTH_HELLO {
                                let kp = EphemeralKeyPair::generate(&mut st.rng)
                                    .expect("deterministic ECDH keypair");
                                let mut nd = [0u8; 16];
                                st.rng.fill_random(&mut nd).expect("deterministic nonce");
                                let mut dev_auth =
                                    Sec2AuthDevice::new(cfg_info.0, 0, &cfg_info.1, 120);
                                let mut out_body = [0u8; SEC2_MAX_BODY_LEN];
                                if let Ok(out_len) = dev_auth.handle_hello(
                                    &body,
                                    kp.public_xy(),
                                    nd,
                                    |peer| kp.agree(peer),
                                    &mut out_body,
                                ) {
                                    st.sec2_auth_dev = Some(dev_auth);
                                    let mut frags = Vec::new();
                                    let _ = encode_sec2_fragments(
                                        wire::CMD_SEC_AUTH as u8,
                                        wire::OD_SEC2_AUTH_HELLO as u8,
                                        &out_body[..out_len],
                                        frag_cap,
                                        |f| {
                                            frags.push(f.to_vec());
                                            Ok::<(), ()>(())
                                        },
                                    );
                                    for f in frags {
                                        emit_ble_reply(&mut st, &f, false);
                                    }
                                }
                            } else if u32::from(sub_op) == wire::OD_SEC2_AUTH_FINISH {
                                if let Some(mut dev_auth) = st.sec2_auth_dev.take() {
                                    let mut out_body = [0u8; 32];
                                    if let Ok((out_len, outcome)) =
                                        dev_auth.handle_finish::<()>(&body, &mut out_body)
                                    {
                                        let mut frags = Vec::new();
                                        let _ = encode_sec2_fragments(
                                            wire::CMD_SEC_AUTH as u8,
                                            wire::OD_SEC2_AUTH_FINISH as u8,
                                            &out_body[..out_len],
                                            frag_cap,
                                            |f| {
                                                frags.push(f.to_vec());
                                                Ok::<(), ()>(())
                                            },
                                        );
                                        for f in frags {
                                            emit_ble_reply(&mut st, &f, false);
                                        }
                                        st.sec2_live = Some(ScriptedBleSec2Session {
                                            k_h2d: outcome.session_keys.k_h2d,
                                            k_d2h: outcome.session_keys.k_d2h,
                                            last_h2d_ctr: 0,
                                            d2h_ctr: 0,
                                        });
                                    } else {
                                        emit_ble_reply(
                                            &mut st,
                                            &[
                                                wire::RESP_NACK as u8,
                                                wire::CMD_SEC_AUTH as u8,
                                                0x03,
                                            ],
                                            false,
                                        );
                                    }
                                }
                            }
                        }
                    } else if op == wire::CMD_DRIVE_WRITE_START {
                        if let Ok(Command::DriveWriteStart {
                            config,
                            initial_data,
                        }) = CommandDecoder::decode_direct(&plain_frame)
                        {
                            let expected_bytes = st.expected_frame_bytes;
                            let mut inf = st
                                .inflater
                                .take()
                                .unwrap_or_else(|| Box::new(BoundedZlibInflater::new()));
                            let start_res = st.direct_rx.begin_drive_write(
                                config,
                                1,
                                expected_bytes,
                                22,
                                &mut *inf,
                                &mut reply,
                            );
                            if let Ok(res) = start_res {
                                if !initial_data.is_empty()
                                    && matches!(res.event, DirectReceiveEvent::Started { .. })
                                {
                                    let mut chunk_buf = [0u8; 512];
                                    let mut cx = Context::from_waker(Waker::noop());
                                    let fut = st.direct_rx.feed_initial_drive_data_async(
                                        initial_data,
                                        &mut *inf,
                                        &mut chunk_buf,
                                        async |_, d| {
                                            sink.extend_from_slice(d);
                                            Ok::<(), ()>(())
                                        },
                                    );
                                    if matches!(
                                        std::pin::pin!(fut).poll(&mut cx),
                                        Poll::Ready(Ok(()))
                                    ) && !sink.is_empty()
                                    {
                                        st.staging_bytes.extend_from_slice(&sink);
                                    }
                                }
                                st.inflater = Some(inf);
                                if res.reply_len > 0 {
                                    emit_ble_reply(&mut st, &reply[..res.reply_len], true);
                                }
                            } else {
                                st.inflater = Some(inf);
                            }
                        }
                    } else if matches!(
                        op,
                        wire::CMD_DIRECT_WRITE_START
                            | wire::CMD_PARTIAL_WRITE_START
                            | wire::CMD_DIRECT_WRITE_DATA
                            | wire::CMD_DIRECT_WRITE_END
                    ) {
                        let mut inf = st
                            .inflater
                            .take()
                            .unwrap_or_else(|| Box::new(BoundedZlibInflater::new()));
                        let handle_res = st.direct_rx.handle_frame(
                            &plain_frame,
                            &mut *inf,
                            &mut reply,
                            |_, d| {
                                sink.extend_from_slice(d);
                                Ok::<(), ()>(())
                            },
                        );
                        st.inflater = Some(inf);
                        if let Ok(res) = handle_res {
                            if !sink.is_empty() {
                                st.staging_bytes.extend_from_slice(&sink);
                            }
                            if res.reply_len > 0 {
                                emit_ble_reply(&mut st, &reply[..res.reply_len], true);
                            }
                            if matches!(res.event, DirectReceiveEvent::RefreshRequested { .. }) {
                                let committed = core::mem::take(&mut st.staging_bytes);
                                st.delivered_bytes.extend_from_slice(&committed);
                                if let Ok(fin) = st.direct_rx.complete_refresh(true, &mut reply) {
                                    emit_ble_reply(&mut st, &reply[..fin.reply_len], true);
                                    st.direct_rx.reset();
                                }
                            }
                        }
                    } else if matches!(
                        op,
                        wire::CMD_PIPE_WRITE_START
                            | wire::CMD_PIPE_WRITE_DATA
                            | wire::CMD_PIPE_WRITE_END
                    ) {
                        let mut reorder = core::mem::take(&mut st.pipe_reorder);
                        let mut inf = st
                            .inflater
                            .take()
                            .unwrap_or_else(|| Box::new(BoundedZlibInflater::new()));
                        let pipe_res = st.pipe_rx.handle_frame(
                            &plain_frame,
                            &mut *inf,
                            &mut reorder,
                            &mut reply,
                            |_, d| {
                                sink.extend_from_slice(d);
                                Ok::<(), ()>(())
                            },
                        );
                        st.inflater = Some(inf);
                        st.pipe_reorder = reorder;
                        if let Ok(res) = pipe_res {
                            if !sink.is_empty() {
                                st.staging_bytes.extend_from_slice(&sink);
                            }
                            if res.reply_len > 0 {
                                emit_ble_reply(&mut st, &reply[..res.reply_len], true);
                            }
                            if matches!(
                                res.event,
                                PipeReceiveEvent::AutoCommitRefreshRequested
                                    | PipeReceiveEvent::RefreshRequested { .. }
                            ) {
                                let committed = core::mem::take(&mut st.staging_bytes);
                                st.delivered_bytes.extend_from_slice(&committed);
                                if let Ok(fin) = st.pipe_rx.complete_refresh(true, &mut reply) {
                                    emit_ble_reply(&mut st, &reply[..fin.reply_len], true);
                                    st.pipe_rx.reset();
                                }
                            }
                        }
                    }

                    if notify_first {
                        if let Some((_, _, _, _, sess)) = st.session.as_mut() {
                            let _ = sess.on_write_completed(cid, tok);
                        }
                        st.events.push_back(CoordinatorEvent::WriteCompleted {
                            device_id,
                            handle,
                            generation,
                            write_id,
                        });
                    }
                }
                _ => {}
            }
        }
        if !st.events.is_empty() {
            if let Some(w) = st.waker.take() {
                w.wake();
            }
        }
    }

    async fn next_event(&mut self) -> Option<CoordinatorEvent> {
        std::future::poll_fn(|cx| {
            let mut st = self.state.lock().unwrap();
            if let Some(ev) = st.events.pop_front() {
                return Poll::Ready(Some(ev));
            }
            st.waker = Some(cx.waker().clone());
            Poll::Pending
        })
        .await
    }
}
