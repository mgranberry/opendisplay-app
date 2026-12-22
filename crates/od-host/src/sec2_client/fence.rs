//! Single-owner connection identity and retirement fence (`OD-29` / `A19`).

use crate::coordinator::types::{ConnectionGeneration, ConnectionHandle, DeviceId};

/// Connection identity tuple tracked by [`Sec2ConnectionFence`].
pub(crate) type ConnId = (DeviceId, ConnectionHandle, ConnectionGeneration);

/// Single-owner connection identity + retirement fence (`A19`).
///
/// Tracks the active connection `(device_id, handle, generation)` and any
/// connection retired synthetically on a terminal SEC2 error so that:
/// - the underlying backend's asynchronous close echo for a retired connection
///   is suppressed (exactly one `Disconnected` reaches the coordinator),
/// - stale notifications/completions for a retired connection are dropped, and
/// - a delayed close echo arriving after a reconnect never clears the new session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Sec2ConnectionFence {
    active: Option<ConnId>,
    retired: Option<ConnId>,
}

/// Decision produced by [`Sec2ConnectionFence::on_backend_disconnect`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DisconnectAction {
    /// Duplicate close echo for a synthetically retired connection; suppress it.
    Suppress,
    /// Forward `Disconnected`; `clear_session` is `true` iff this matched the active connection.
    Forward { clear_session: bool },
}

impl Sec2ConnectionFence {
    pub(crate) const fn new() -> Self {
        Self {
            active: None,
            retired: None,
        }
    }

    pub(crate) fn on_connected(&mut self, conn: ConnId) {
        self.active = Some(conn);
        if self.retired == Some(conn) {
            self.retired = None;
        }
    }

    /// Marks `conn` as synthetically retired (caller emits `Disconnected` once).
    pub(crate) fn retire_terminal(&mut self, conn: ConnId) {
        if self.active == Some(conn) {
            self.active = None;
        }
        self.retired = Some(conn);
    }

    /// A close echo can retire the tombstone before the last queued callback.
    pub(crate) fn is_active(&self, conn: ConnId) -> bool {
        self.active == Some(conn)
    }

    /// Returns `true` when an active connection has been recorded.
    pub(crate) fn has_active(&self) -> bool {
        self.active.is_some()
    }

    /// Returns `true` when an event for `conn` belongs to the retired connection.
    pub(crate) fn is_retired(&self, conn: ConnId) -> bool {
        self.retired == Some(conn)
    }

    /// Classifies an incoming backend `Disconnected` event for `conn`.
    pub(crate) fn on_backend_disconnect(&mut self, conn: ConnId) -> DisconnectAction {
        if self.retired == Some(conn) {
            self.retired = None;
            return DisconnectAction::Suppress;
        }
        let clear_session = self.active.is_none() || self.active == Some(conn);
        if clear_session {
            self.active = None;
        }
        DisconnectAction::Forward { clear_session }
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    fn any_conn() -> ConnId {
        (
            DeviceId(kani::any()),
            ConnectionHandle(kani::any()),
            ConnectionGeneration(kani::any()),
        )
    }

    #[kani::proof]
    fn proof_od29_a19_retired_disconnect_echo_suppressed_exactly_once() {
        let mut fence = Sec2ConnectionFence::new();
        let c1 = any_conn();
        fence.on_connected(c1);
        fence.retire_terminal(c1);
        assert!(fence.is_retired(c1));
        assert!(fence.on_backend_disconnect(c1) == DisconnectAction::Suppress);
        assert!(!fence.is_retired(c1));
    }

    #[kani::proof]
    fn proof_od29_a19_delayed_echo_after_reconnect_preserves_new_session() {
        let mut fence = Sec2ConnectionFence::new();
        let c1 = any_conn();
        let c2 = any_conn();
        kani::assume(c1 != c2);
        fence.on_connected(c1);
        fence.retire_terminal(c1);
        fence.on_connected(c2);
        assert!(fence.is_retired(c1));
        assert!(!fence.is_retired(c2));
        // Delayed echo for c1 is suppressed and does NOT disturb c2.
        assert!(fence.on_backend_disconnect(c1) == DisconnectAction::Suppress);
        // Normal disconnect for c2 clears c2's session and forwards once.
        assert!(
            fence.on_backend_disconnect(c2)
                == DisconnectAction::Forward {
                    clear_session: true
                }
        );
    }

    #[kani::proof]
    fn proof_od29_a19_stale_unretired_disconnect_does_not_clear_active_session() {
        let mut fence = Sec2ConnectionFence::new();
        let c1 = any_conn();
        let c2 = any_conn();
        kani::assume(c1 != c2);
        fence.on_connected(c2);
        assert!(
            fence.on_backend_disconnect(c1)
                == DisconnectAction::Forward {
                    clear_session: false
                }
        );
        // c2 remains active.
        assert!(
            fence.on_backend_disconnect(c2)
                == DisconnectAction::Forward {
                    clear_session: true
                }
        );
    }

    #[kani::proof]
    fn proof_od29_a20_only_current_identity_after_close() {
        let mut fence = Sec2ConnectionFence::new();
        let old = any_conn();
        let current = any_conn();
        let event = any_conn();
        kani::assume(old != current);
        fence.on_connected(old);
        fence.retire_terminal(old);
        assert!(!fence.is_active(old));
        fence.on_connected(current);
        if kani::any() {
            fence.on_backend_disconnect(old);
        }
        assert!(fence.is_active(event) == (event == current));
        kani::cover!(event == old, "late callback");
        kani::cover!(event == current, "current callback");
    }
}
