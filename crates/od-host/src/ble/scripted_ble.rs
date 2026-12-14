//! Reusable scripted BLE traces and adapter harness independent of `btleplug`.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::task::{Poll, Waker};

use od_proto::direct::TransferCapabilities;
use od_proto::direct_receiver::{
    DirectReceiveEvent, DirectReceiver, DirectReceiverConfig, NoInflater,
};
use od_proto::generated::wire_constants as wire;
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
    /// Rejects subscription on connect.
    FailSubscribe,
}

struct ScriptedBleState {
    next_conn: u64,
    mtu_limits: BleMtuLimits,
    props: BleCharacteristicProps,
    supports_ordered_drain: bool,
    fault: BleFaultScript,
    total_writes: usize,
    session: Option<(
        DeviceId,
        RouteId,
        ConnectionHandle,
        ConnectionGeneration,
        BleAdapterSession,
    )>,
    direct_rx: DirectReceiver,
    pipe_rx: PipeReceiver,
    pipe_reorder: Vec<u8>,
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
                mtu_limits,
                props: BleCharacteristicProps {
                    write: true,
                    write_without_response: true,
                    notify: true,
                },
                supports_ordered_drain: false,
                fault,
                total_writes: 0,
                session: None,
                direct_rx,
                pipe_rx,
                pipe_reorder: vec![0u8; 8 * 512],
                delivered_bytes: Vec::new(),
                events: VecDeque::new(),
                waker: None,
            })),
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

                    let op = frame.get(1).copied().map(u32::from).unwrap_or(0);
                    let mut inf = NoInflater;
                    let mut reply = [0u8; 16];
                    let mut sink = Vec::new();
                    if matches!(
                        op,
                        wire::CMD_DIRECT_WRITE_START
                            | wire::CMD_PARTIAL_WRITE_START
                            | wire::CMD_DIRECT_WRITE_DATA
                            | wire::CMD_DIRECT_WRITE_END
                    ) {
                        if let Ok(res) =
                            st.direct_rx
                                .handle_frame(&frame, &mut inf, &mut reply, |_, d| {
                                    sink.extend_from_slice(d);
                                    Ok::<(), ()>(())
                                })
                        {
                            if !sink.is_empty() {
                                st.delivered_bytes.extend_from_slice(&sink);
                            }
                            if res.reply_len > 0 {
                                if let Some((_, _, _, _, sess)) = st.session.as_mut() {
                                    let _ =
                                        sess.on_notification(cid, reply[..res.reply_len].to_vec());
                                }
                                st.events.push_back(CoordinatorEvent::Notification {
                                    device_id,
                                    handle,
                                    generation,
                                    frame: reply[..res.reply_len].to_vec(),
                                });
                            }
                            if matches!(res.event, DirectReceiveEvent::RefreshRequested { .. }) {
                                if let Ok(fin) = st.direct_rx.complete_refresh(true, &mut reply) {
                                    st.events.push_back(CoordinatorEvent::Notification {
                                        device_id,
                                        handle,
                                        generation,
                                        frame: reply[..fin.reply_len].to_vec(),
                                    });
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
                        let pipe_res = st.pipe_rx.handle_frame(
                            &frame,
                            &mut inf,
                            &mut reorder,
                            &mut reply,
                            |_, d| {
                                sink.extend_from_slice(d);
                                Ok::<(), ()>(())
                            },
                        );
                        st.pipe_reorder = reorder;
                        if let Ok(res) = pipe_res {
                            if !sink.is_empty() {
                                st.delivered_bytes.extend_from_slice(&sink);
                            }
                            if res.reply_len > 0 {
                                st.events.push_back(CoordinatorEvent::Notification {
                                    device_id,
                                    handle,
                                    generation,
                                    frame: reply[..res.reply_len].to_vec(),
                                });
                            }
                            if matches!(
                                res.event,
                                PipeReceiveEvent::AutoCommitRefreshRequested
                                    | PipeReceiveEvent::RefreshRequested { .. }
                            ) {
                                if let Ok(fin) = st.pipe_rx.complete_refresh(true, &mut reply) {
                                    st.events.push_back(CoordinatorEvent::Notification {
                                        device_id,
                                        handle,
                                        generation,
                                        frame: reply[..fin.reply_len].to_vec(),
                                    });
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
