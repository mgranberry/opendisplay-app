//! Narrow async BLE central transport trait and timeout policy (`OD-105`).

use crate::gatt_reply::att_payload_cap_for_mtu;
use embassy_time::Duration;

/// Timeout policy for [`crate::central::CentralSession`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CentralTimeouts {
    /// Per-progress notification deadline while reading device configuration (`0x0040`).
    ///
    /// Renewed only when a notification advances reassembly (`ReadProgress::Pending`),
    /// never on duplicate chunks.
    pub config_read: Duration,
    /// Overall wall-clock deadline for an entire `CMD_READ_CONFIG` (`0x0040`) exchange.
    pub config_read_total: Duration,
    /// Pipe/Direct ACK retry (PTO) deadline.
    pub ack: Duration,
    /// Pipe short-tail flush probe deadline.
    pub tail_probe: Duration,
    /// Upload command/data inactivity deadline before display refresh.
    pub inactivity: Duration,
    /// Display refresh confirmation deadline (`0x0073` `RESP_DIRECT_WRITE_REFRESH_SUCCESS`).
    pub refresh: Duration,
    /// Single GATT write completion deadline.
    pub write: Duration,
}

impl Default for CentralTimeouts {
    fn default() -> Self {
        Self {
            config_read: Duration::from_secs(5),
            config_read_total: Duration::from_secs(15),
            ack: Duration::from_millis(1500),
            tail_probe: Duration::from_millis(250),
            inactivity: Duration::from_secs(15),
            refresh: Duration::from_secs(45),
            write: Duration::from_secs(5),
        }
    }
}

/// Non-blocking notification poll outcome returned by [`CentralLink::try_next_notification`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TryNotification {
    /// No notification is currently queued.
    Empty,
    /// A notification of `len` bytes was copied into the caller's buffer.
    Message(usize),
    /// The peer disconnected cleanly.
    Disconnected,
}

/// Narrow async transport seam for a connected OpenDisplay `0x2446` GATT characteristic.
///
/// Implemented by [`crate::central::TroubleCentralLink`] for real `trouble-host`
/// radios and by deterministic mock links in host unit/integration tests.
#[allow(async_fn_in_trait)]
pub trait CentralLink {
    type Error: core::fmt::Debug;

    /// Negotiated ATT MTU in bytes (minimum 23).
    fn att_mtu(&self) -> u16;

    /// Usable OpenDisplay GATT payload capacity (`min(att_mtu - 3, 244)`).
    fn max_payload(&self) -> usize {
        att_payload_cap_for_mtu(self.att_mtu())
    }

    /// Write a frame to the `0x2446` command characteristic.
    ///
    /// `with_response = false` uses GATT Write Without Response (streaming data);
    /// `with_response = true` uses GATT Write With Response (control/config).
    async fn write(&mut self, data: &[u8], with_response: bool) -> Result<(), Self::Error>;

    /// Await the next notification from the `0x2446` characteristic, copying it
    /// into `out` and returning `Ok(Some(len))`.
    ///
    /// Returns `Ok(None)` when the peer disconnects cleanly.
    async fn next_notification(&mut self, out: &mut [u8]) -> Result<Option<usize>, Self::Error>;

    /// Non-blocking poll for an already-queued notification from the `0x2446`
    /// characteristic. Used between writes to drain burst replies promptly.
    fn try_next_notification(&mut self, _out: &mut [u8]) -> Result<TryNotification, Self::Error> {
        Ok(TryNotification::Empty)
    }
}
