//! Transparent [`AsyncTransport`] decorator for SEC2 authentication and
//! SECTION 10 record sealing/opening.

use std::collections::VecDeque;

use od_proto::crypto::CRYPTO_KEY_LEN;

use crate::coordinator::types::{
    ConnectFailureKind, ConnectionGeneration, ConnectionHandle, CoordinatorEffect,
    CoordinatorEvent, DeviceId, WriteId,
};
use crate::update::AsyncTransport;

use super::fence::{DisconnectAction, Sec2ConnectionFence};
use super::{sec2_authenticate_async, Sec2ClientSession, Sec2FrameLink};

/// Transparent [`AsyncTransport`] decorator that performs SEC2 authentication on
/// `Connected` and seals/opens application frames when an encryption key is configured.
pub struct Sec2AsyncTransport<T> {
    pub(super) inner: T,
    key: Option<[u8; CRYPTO_KEY_LEN]>,
    frag_max: usize,
    pub(super) session: Option<Sec2ClientSession>,
    pub(super) fence: Sec2ConnectionFence,
    pending_events: VecDeque<CoordinatorEvent>,
    next_internal_write_id: u64,
}

impl<T> Sec2AsyncTransport<T> {
    pub fn new(inner: T, key: Option<[u8; CRYPTO_KEY_LEN]>, frag_max: usize) -> Self {
        Self {
            inner,
            key,
            frag_max,
            session: None,
            fence: Sec2ConnectionFence::new(),
            pending_events: VecDeque::new(),
            next_internal_write_id: u64::MAX,
        }
    }

    pub fn into_inner(self) -> T {
        self.inner
    }

    fn alloc_internal_write_id(&mut self) -> WriteId {
        let id = WriteId(self.next_internal_write_id);
        self.next_internal_write_id = self.next_internal_write_id.saturating_sub(1);
        id
    }
}

impl<T: AsyncTransport> AsyncTransport for Sec2AsyncTransport<T> {
    async fn dispatch(&mut self, effects: Vec<CoordinatorEffect>, now_ms: u64) {
        if self.session.is_none() {
            self.inner.dispatch(effects, now_ms).await;
            return;
        }
        let mut sealed_effects = Vec::with_capacity(effects.len());
        for effect in effects {
            match effect {
                CoordinatorEffect::Transmit {
                    device_id,
                    handle,
                    generation,
                    write_id,
                    frame,
                } => {
                    let Some(sess) = self.session.as_mut() else {
                        return;
                    };
                    match sess.seal_h2d(&frame) {
                        Ok(sealed) => sealed_effects.push(CoordinatorEffect::Transmit {
                            device_id,
                            handle,
                            generation,
                            write_id,
                            frame: sealed,
                        }),
                        Err(reason) => {
                            // Fail closed (A16 + A19): never transmit unsealed plaintext or any
                            // remaining unsent batch frames; retire this connection generation
                            // once and suppress the backend's subsequent close echo.
                            self.session = None;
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
                }
                other => sealed_effects.push(other),
            }
        }
        self.inner.dispatch(sealed_effects, now_ms).await;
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
                    self.session = None;
                    self.fence.on_connected((device_id, handle, generation));
                    let Some(key) = self.key else {
                        return Some(CoordinatorEvent::Connected {
                            device_id,
                            route_id,
                            handle,
                            generation,
                        });
                    };

                    struct HandshakeLink<'a, T> {
                        inner: &'a mut T,
                        device_id: DeviceId,
                        handle: ConnectionHandle,
                        generation: ConnectionGeneration,
                        fence: &'a mut Sec2ConnectionFence,
                        next_wid: WriteId,
                        internal_wids: Vec<WriteId>,
                        deferred: VecDeque<CoordinatorEvent>,
                    }

                    impl<T: AsyncTransport> Sec2FrameLink for HandshakeLink<'_, T> {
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
                                    }) if !self
                                        .fence
                                        .is_active((device_id, handle, generation)) =>
                                    {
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
                                    ) if !self.fence.is_active((device_id, handle, generation)) => {
                                        continue
                                    }
                                    Some(CoordinatorEvent::Notification { frame, .. }) => {
                                        return Ok(frame);
                                    }
                                    Some(CoordinatorEvent::WriteCompleted { write_id, .. })
                                        if self.internal_wids.contains(&write_id) =>
                                    {
                                        continue;
                                    }
                                    Some(CoordinatorEvent::WriteFailed {
                                        write_id,
                                        reason,
                                        ..
                                    }) if self.internal_wids.contains(&write_id) => {
                                        return Err(format!("SEC2 write failed: {reason}"));
                                    }
                                    Some(CoordinatorEvent::Disconnected { .. }) => {
                                        return Err("disconnected during SEC2 handshake".into());
                                    }
                                    Some(other) => self.deferred.push_back(other),
                                    None => {
                                        return Err("transport closed during SEC2 handshake".into());
                                    }
                                }
                            }
                        }
                    }

                    let next_wid = self.alloc_internal_write_id();
                    let frag_max = self.frag_max;
                    let mut hlink = HandshakeLink {
                        inner: &mut self.inner,
                        device_id,
                        handle,
                        generation,
                        fence: &mut self.fence,
                        next_wid,
                        internal_wids: Vec::new(),
                        deferred: VecDeque::new(),
                    };
                    let auth_res = sec2_authenticate_async(&key, frag_max, &mut hlink).await;
                    let next_wid_after = hlink.next_wid.0;
                    let deferred = hlink.deferred;
                    self.next_internal_write_id = next_wid_after;
                    match auth_res {
                        Ok(maybe_sess) => {
                            self.session = maybe_sess;
                            self.pending_events.extend(deferred);
                            return Some(CoordinatorEvent::Connected {
                                device_id,
                                route_id,
                                handle,
                                generation,
                            });
                        }
                        Err(reason) => {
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
                            return Some(CoordinatorEvent::ConnectFailed {
                                device_id,
                                route_id,
                                generation,
                                kind: ConnectFailureKind::AuthFailed,
                                reason,
                            });
                        }
                    }
                }
                CoordinatorEvent::Notification {
                    device_id,
                    handle,
                    generation,
                    frame,
                } => {
                    if !self.fence.is_active((device_id, handle, generation)) {
                        continue;
                    }
                    if let Some(sess) = self.session.as_mut() {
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
                                self.session = None;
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
                    } else {
                        return Some(CoordinatorEvent::Notification {
                            device_id,
                            handle,
                            generation,
                            frame,
                        });
                    }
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
                } if !self.fence.is_active((device_id, handle, generation)) => {
                    continue;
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
                            self.session = None;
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
