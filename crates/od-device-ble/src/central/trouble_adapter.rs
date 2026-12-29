//! `trouble-host 0.8.0` GATT central adapter implementing [`CentralLink`] (`OD-105`).

use crate::central::link::{CentralLink, TryNotification};
use crate::OPENDISPLAY_BLE_SERVICE_UUID_16;
use embassy_futures::poll_once;
use embassy_futures::select::{select, Either};
use trouble_host::config::{GATT_CLIENT_NOTIFICATION_MTU, GATT_CLIENT_NOTIFICATION_QUEUE_SIZE};
use trouble_host::gatt::{GattClient, NotificationListener};
use trouble_host::prelude::*;

/// Compile-time guard ensuring TrouBLE's GATT notification queue has burst capacity
/// (default is 1, which silently evicts back-to-back config chunks and upload replies).
const _: () = assert!(GATT_CLIENT_NOTIFICATION_QUEUE_SIZE >= 16);

/// Errors returned while discovering, subscribing, or exchanging frames via `trouble-host`.
#[derive(Debug)]
pub enum TroubleCentralError<E> {
    Host(BleHostError<E>),
    ServiceNotFound,
    CharacteristicNotFound,
    NotificationTooLarge { len: usize, cap: usize },
}

impl<E> From<BleHostError<E>> for TroubleCentralError<E> {
    fn from(err: BleHostError<E>) -> Self {
        Self::Host(err)
    }
}

/// Connected `trouble-host` GATT central link to an OpenDisplay `0x2446` characteristic.
///
/// Holds a shared reference to the active [`Connection`] so [`Self::att_mtu`]
/// tracks post-exchange MTU updates dynamically and [`Self::next_notification`]
/// races notification intake against `ConnectionEvent::Disconnected` instead of
/// hanging on `NotificationListener::next()` after peer disconnect.
///
/// Callers should drive `GattClient::task()` concurrently (e.g. via `join` /
/// `select`) and avoid a second independent consumer of `conn.next()`.
pub struct TroubleCentralLink<'a, C: Controller, P: PacketPool, const MAX_SERVICES: usize> {
    client: &'a GattClient<'a, C, P, MAX_SERVICES>,
    conn: &'a Connection<'a, P>,
    characteristic: Characteristic<[u8]>,
    listener: NotificationListener<'a, GATT_CLIENT_NOTIFICATION_MTU>,
}

impl<'a, C: Controller, P: PacketPool, const MAX_SERVICES: usize>
    TroubleCentralLink<'a, C, P, MAX_SERVICES>
{
    /// Discover the `0x2446` OpenDisplay primary service and command characteristic,
    /// enable CCCD notifications, and bind the active [`Connection`].
    pub async fn discover_and_subscribe(
        client: &'a GattClient<'a, C, P, MAX_SERVICES>,
        conn: &'a Connection<'a, P>,
    ) -> Result<Self, TroubleCentralError<C::Error>> {
        let uuid = Uuid::new_short(OPENDISPLAY_BLE_SERVICE_UUID_16);
        let services = client.services_by_uuid(&uuid).await?;
        let service = services
            .first()
            .ok_or(TroubleCentralError::ServiceNotFound)?;
        let characteristic = client
            .characteristic_by_uuid::<[u8]>(service, &uuid)
            .await
            .map_err(|err| match err {
                BleHostError::BleHost(Error::NotFound) => {
                    TroubleCentralError::CharacteristicNotFound
                }
                other => TroubleCentralError::Host(other),
            })?;
        let listener = client.subscribe(&characteristic, false).await?;
        Ok(Self {
            client,
            conn,
            characteristic,
            listener,
        })
    }
}

async fn wait_for_connection_disconnect<P: PacketPool>(conn: &Connection<'_, P>) {
    loop {
        if !conn.is_connected() {
            return;
        }
        if matches!(conn.next().await, ConnectionEvent::Disconnected { .. }) {
            return;
        }
    }
}

impl<C: Controller, P: PacketPool, const MAX_SERVICES: usize> CentralLink
    for TroubleCentralLink<'_, C, P, MAX_SERVICES>
where
    C::Error: core::fmt::Debug,
{
    type Error = TroubleCentralError<C::Error>;

    fn att_mtu(&self) -> u16 {
        self.conn.att_mtu()
    }

    async fn write(&mut self, data: &[u8], with_response: bool) -> Result<(), Self::Error> {
        if !self.conn.is_connected() {
            return Err(TroubleCentralError::Host(BleHostError::BleHost(
                Error::Disconnected,
            )));
        }
        if with_response {
            self.client
                .write_characteristic(&self.characteristic, data)
                .await?;
        } else {
            self.client
                .write_characteristic_without_response(&self.characteristic, data)
                .await?;
        }
        Ok(())
    }

    async fn next_notification(&mut self, out: &mut [u8]) -> Result<Option<usize>, Self::Error> {
        if !self.conn.is_connected() {
            return Ok(None);
        }
        match select(
            self.listener.next(),
            wait_for_connection_disconnect(self.conn),
        )
        .await
        {
            Either::First(notif) => {
                let bytes = notif.as_ref();
                if bytes.len() > out.len() {
                    return Err(TroubleCentralError::NotificationTooLarge {
                        len: bytes.len(),
                        cap: out.len(),
                    });
                }
                out[..bytes.len()].copy_from_slice(bytes);
                Ok(Some(bytes.len()))
            }
            Either::Second(()) => Ok(None),
        }
    }

    fn try_next_notification(&mut self, out: &mut [u8]) -> Result<TryNotification, Self::Error> {
        if !self.conn.is_connected() {
            return Ok(TryNotification::Disconnected);
        }
        match poll_once(self.listener.next()) {
            core::task::Poll::Ready(notif) => {
                let bytes = notif.as_ref();
                if bytes.len() > out.len() {
                    return Err(TroubleCentralError::NotificationTooLarge {
                        len: bytes.len(),
                        cap: out.len(),
                    });
                }
                out[..bytes.len()].copy_from_slice(bytes);
                Ok(TryNotification::Message(bytes.len()))
            }
            core::task::Poll::Pending => Ok(TryNotification::Empty),
        }
    }
}
