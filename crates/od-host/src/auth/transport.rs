//! [`AsyncTransport`] decorator executing `CoordinatorEffect::StartAuth` for
//! both SEC2 (`0x0054`/`0x0056` + SECTION 10 record sealing) and legacy v1
//! (`0x0050` two-step challenge/response).

use std::collections::VecDeque;

use crate::coordinator::types::{
    AuthOutcome, ConnectionGeneration, ConnectionHandle, CoordinatorEffect, CoordinatorEvent,
    DeviceId, WriteId,
};
use crate::sec2_client::fence::{DisconnectAction, Sec2ConnectionFence};
use crate::sec2_client::{sec2_authenticate_async, Sec2ClientSession, Sec2FrameLink};
use crate::update::AsyncTransport;
use crate::vault::AuthProtocol;

use super::{v1_authenticate_async, VaultAuthHandle};

/// Transport decorator that executes `CoordinatorEffect::StartAuth` using
/// credentials resolved by [`super::VaultAuthenticator`] and transparently
/// seals/opens SEC2 SECTION 10 records once a SEC2 session is established.
pub struct VaultAuthTransport<T> {
    inner: T,
    handle: VaultAuthHandle,
    frag_max: usize,
    sec2_session: Option<Sec2ClientSession>,
    fence: Sec2ConnectionFence,
    active_conn: Option<(DeviceId, ConnectionHandle, ConnectionGeneration)>,
    pending_events: VecDeque<CoordinatorEvent>,
    next_internal_write_id: u64,
}

impl<T> VaultAuthTransport<T> {
    pub fn new(inner: T, handle: VaultAuthHandle, frag_max: usize) -> Self {
        Self {
            inner,
            handle,
            frag_max,
            sec2_session: None,
            fence: Sec2ConnectionFence::new(),
            active_conn: None,
            pending_events: VecDeque::new(),
            next_internal_write_id: u64::MAX,
        }
    }

    pub fn into_inner(self) -> T {
        self.inner
    }

    pub fn inner(&self) -> &T {
        &self.inner
    }

    pub fn inner_mut(&mut self) -> &mut T {
        &mut self.inner
    }

    /// Returns the actual [`od_proto::budget::ProtectionOverhead`] negotiated
    /// on the active connection (`Sec2H2d` when a SEC2 record session is active,
    /// `Plain` when connected to an open/unclaimed or v1 peer, `OD-165`).
    pub const fn negotiated_protection_overhead(&self) -> od_proto::budget::ProtectionOverhead {
        if self.sec2_session.is_some() {
            od_proto::budget::ProtectionOverhead::Sec2H2d
        } else {
            od_proto::budget::ProtectionOverhead::Plain
        }
    }

    fn alloc_internal_write_id(&mut self) -> WriteId {
        let id = WriteId(self.next_internal_write_id);
        self.next_internal_write_id = self.next_internal_write_id.saturating_sub(1);
        id
    }
}

struct AuthHandshakeLink<'a, T> {
    inner: &'a mut T,
    device_id: DeviceId,
    handle: ConnectionHandle,
    generation: ConnectionGeneration,
    fence: &'a mut Sec2ConnectionFence,
    next_wid: WriteId,
    internal_wids: Vec<WriteId>,
    deferred: VecDeque<CoordinatorEvent>,
}

impl<T: AsyncTransport> Sec2FrameLink for AuthHandshakeLink<'_, T> {
    async fn send_frame(&mut self, frag: &[u8]) -> Result<(), String> {
        let wid = self.next_wid;
        self.next_wid = WriteId(self.next_wid.0.saturating_sub(1));
        self.internal_wids.push(wid);
        self.inner
            .dispatch(
                vec![CoordinatorEffect::Transmit {
                    device_id: self.device_id,
                    handle: self.handle,
                    generation: self.generation,
                    write_id: wid,
                    frame: frag.to_vec(),
                }],
                0,
            )
            .await;
        Ok(())
    }

    async fn recv_frame(&mut self) -> Result<Vec<u8>, String> {
        loop {
            match self.inner.next_event().await {
                Some(CoordinatorEvent::Disconnected {
                    device_id,
                    handle,
                    generation,
                }) if !self.fence.is_active((device_id, handle, generation)) => {
                    self.fence
                        .on_backend_disconnect((device_id, handle, generation));
                    continue;
                }
                Some(
                    CoordinatorEvent::Notification {
                        device_id,
                        handle,
                        generation,
                        ..
                    }
                    | CoordinatorEvent::WriteCompleted {
                        device_id,
                        handle,
                        generation,
                        ..
                    }
                    | CoordinatorEvent::WriteFailed {
                        device_id,
                        handle,
                        generation,
                        ..
                    },
                ) if !self.fence.is_active((device_id, handle, generation)) => continue,
                Some(CoordinatorEvent::Notification { frame, .. }) => return Ok(frame),
                Some(CoordinatorEvent::WriteCompleted { write_id, .. })
                    if self.internal_wids.contains(&write_id) =>
                {
                    continue;
                }
                Some(CoordinatorEvent::WriteFailed {
                    write_id, reason, ..
                }) if self.internal_wids.contains(&write_id) => {
                    return Err(format!("auth write failed: {reason}"));
                }
                Some(CoordinatorEvent::Disconnected { .. }) => {
                    return Err("disconnected during authentication handshake".into());
                }
                Some(other) => self.deferred.push_back(other),
                None => return Err("transport closed during authentication handshake".into()),
            }
        }
    }
}

impl<T: AsyncTransport> AsyncTransport for VaultAuthTransport<T> {
    async fn dispatch(&mut self, effects: Vec<CoordinatorEffect>, now_ms: u64) {
        let mut forward = Vec::with_capacity(effects.len());
        for effect in effects {
            match effect {
                CoordinatorEffect::StartAuth {
                    device_id,
                    generation,
                    request_id,
                } => {
                    if !forward.is_empty() {
                        self.inner
                            .dispatch(std::mem::take(&mut forward), now_ms)
                            .await;
                    }
                    let Some(spec) = self.handle.take((device_id, generation, request_id)) else {
                        self.pending_events
                            .push_back(CoordinatorEvent::AuthCompleted {
                                device_id,
                                generation,
                                request_id,
                                outcome: AuthOutcome::Failed(
                                    "missing pending auth specification".into(),
                                ),
                            });
                        continue;
                    };
                    let Some((active_dev, conn_handle, active_gen)) = self.active_conn else {
                        self.pending_events
                            .push_back(CoordinatorEvent::AuthCompleted {
                                device_id,
                                generation,
                                request_id,
                                outcome: AuthOutcome::Failed(
                                    "cannot authenticate without active connection".into(),
                                ),
                            });
                        continue;
                    };
                    if active_dev != device_id || active_gen != generation {
                        self.pending_events
                            .push_back(CoordinatorEvent::AuthCompleted {
                                device_id,
                                generation,
                                request_id,
                                outcome: AuthOutcome::Failed(
                                    "stale connection generation for StartAuth".into(),
                                ),
                            });
                        continue;
                    }

                    // A fresh authentication handshake always resets any prior SEC2 session.
                    self.sec2_session = None;
                    let next_wid = self.alloc_internal_write_id();
                    let frag_max = self.frag_max;
                    let mut hlink = AuthHandshakeLink {
                        inner: &mut self.inner,
                        device_id,
                        handle: conn_handle,
                        generation,
                        fence: &mut self.fence,
                        next_wid,
                        internal_wids: Vec::new(),
                        deferred: VecDeque::new(),
                    };

                    let outcome = match spec.protocol {
                        AuthProtocol::Sec2Ecdh => {
                            match sec2_authenticate_async(
                                spec.key.expose_bytes(),
                                frag_max,
                                &mut hlink,
                            )
                            .await
                            {
                                Ok(Some(sess)) => {
                                    self.sec2_session = Some(sess);
                                    AuthOutcome::Authenticated {
                                        expires_at: spec.expires_at(now_ms),
                                        session_tag: spec.session_tag,
                                    }
                                }
                                Ok(None) => AuthOutcome::Authenticated {
                                    expires_at: None,
                                    session_tag: spec.session_tag,
                                },
                                Err(reason) => AuthOutcome::Failed(reason),
                            }
                        }
                        AuthProtocol::V1Challenge => {
                            match v1_authenticate_async(spec.key.expose_bytes(), &mut hlink).await {
                                Ok(_v1_session) => AuthOutcome::Authenticated {
                                    expires_at: spec.expires_at(now_ms),
                                    session_tag: spec.session_tag,
                                },
                                Err(reason) => AuthOutcome::Failed(reason),
                            }
                        }
                        AuthProtocol::None => AuthOutcome::Authenticated {
                            expires_at: spec.expires_at(now_ms),
                            session_tag: spec.session_tag,
                        },
                    };
                    self.next_internal_write_id = hlink.next_wid.0;
                    self.pending_events.extend(hlink.deferred);
                    self.pending_events
                        .push_back(CoordinatorEvent::AuthCompleted {
                            device_id,
                            generation,
                            request_id,
                            outcome,
                        });
                }
                CoordinatorEffect::Transmit {
                    device_id,
                    handle,
                    generation,
                    write_id,
                    frame,
                } => {
                    if let Some(sess) = self.sec2_session.as_mut() {
                        match sess.seal_h2d(&frame) {
                            Ok(sealed) => forward.push(CoordinatorEffect::Transmit {
                                device_id,
                                handle,
                                generation,
                                write_id,
                                frame: sealed,
                            }),
                            Err(reason) => {
                                self.sec2_session = None;
                                self.active_conn = None;
                                self.fence.retire_terminal((device_id, handle, generation));
                                self.pending_events
                                    .push_back(CoordinatorEvent::WriteFailed {
                                        device_id,
                                        handle,
                                        generation,
                                        write_id,
                                        reason,
                                    });
                                self.pending_events
                                    .push_back(CoordinatorEvent::Disconnected {
                                        device_id,
                                        handle,
                                        generation,
                                    });
                                self.inner
                                    .dispatch(
                                        vec![CoordinatorEffect::Disconnect {
                                            device_id,
                                            handle,
                                            generation,
                                        }],
                                        now_ms,
                                    )
                                    .await;
                                return;
                            }
                        }
                    } else {
                        forward.push(CoordinatorEffect::Transmit {
                            device_id,
                            handle,
                            generation,
                            write_id,
                            frame,
                        });
                    }
                }
                other => forward.push(other),
            }
        }
        if !forward.is_empty() {
            self.inner.dispatch(forward, now_ms).await;
        }
    }

    async fn next_event(&mut self) -> Option<CoordinatorEvent> {
        loop {
            if let Some(ev) = self.pending_events.pop_front() {
                return Some(ev);
            }
            let ev = self.inner.next_event().await?;
            match ev {
                CoordinatorEvent::Connected {
                    device_id,
                    route_id,
                    handle,
                    generation,
                } => {
                    self.sec2_session = None;
                    self.active_conn = Some((device_id, handle, generation));
                    self.fence.on_connected((device_id, handle, generation));
                    return Some(CoordinatorEvent::Connected {
                        device_id,
                        route_id,
                        handle,
                        generation,
                    });
                }
                CoordinatorEvent::Notification {
                    device_id,
                    handle,
                    generation,
                    frame,
                } => {
                    let conn = (device_id, handle, generation);
                    if self.fence.is_retired(conn)
                        || (self.fence.has_active() && !self.fence.is_active(conn))
                    {
                        continue;
                    }
                    if !self.fence.has_active() {
                        self.fence.on_connected(conn);
                        self.active_conn = Some(conn);
                    }
                    if let Some(sess) = self.sec2_session.as_mut() {
                        match sess.open_d2h(&frame) {
                            Ok(plain) => {
                                return Some(CoordinatorEvent::Notification {
                                    device_id,
                                    handle,
                                    generation,
                                    frame: plain,
                                });
                            }
                            Err(_) => {
                                self.sec2_session = None;
                                self.active_conn = None;
                                self.fence.retire_terminal((device_id, handle, generation));
                                self.inner
                                    .dispatch(
                                        vec![CoordinatorEffect::Disconnect {
                                            device_id,
                                            handle,
                                            generation,
                                        }],
                                        0,
                                    )
                                    .await;
                                return Some(CoordinatorEvent::Disconnected {
                                    device_id,
                                    handle,
                                    generation,
                                });
                            }
                        }
                    }
                    return Some(CoordinatorEvent::Notification {
                        device_id,
                        handle,
                        generation,
                        frame,
                    });
                }
                CoordinatorEvent::WriteCompleted {
                    device_id,
                    handle,
                    generation,
                    ..
                }
                | CoordinatorEvent::WriteFailed {
                    device_id,
                    handle,
                    generation,
                    ..
                } => {
                    let conn = (device_id, handle, generation);
                    if self.fence.is_retired(conn)
                        || (self.fence.has_active() && !self.fence.is_active(conn))
                    {
                        continue;
                    }
                    if !self.fence.has_active() {
                        self.fence.on_connected(conn);
                        self.active_conn = Some(conn);
                    }
                    return Some(ev);
                }
                CoordinatorEvent::Disconnected {
                    device_id,
                    handle,
                    generation,
                } => match self
                    .fence
                    .on_backend_disconnect((device_id, handle, generation))
                {
                    DisconnectAction::Suppress => continue,
                    DisconnectAction::Forward { clear_session } => {
                        if clear_session {
                            self.sec2_session = None;
                            self.active_conn = None;
                        }
                        return Some(CoordinatorEvent::Disconnected {
                            device_id,
                            handle,
                            generation,
                        });
                    }
                },
                other => return Some(other),
            }
        }
    }
}
