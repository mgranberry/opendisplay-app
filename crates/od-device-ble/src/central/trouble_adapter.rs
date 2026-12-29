//! `trouble-host 0.8.0` GATT central adapter implementing [`CentralLink`] (`OD-105`).

use crate::central::link::CentralLink;
use crate::OPENDISPLAY_BLE_SERVICE_UUID_16;
use trouble_host::config::GATT_CLIENT_NOTIFICATION_MTU;
use trouble_host::gatt::{GattClient, NotificationListener};
use trouble_host::prelude::*;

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
pub struct TroubleCentralLink<'a, C: Controller, P: PacketPool, const MAX_SERVICES: usize> {
    client: &'a GattClient<'a, C, P, MAX_SERVICES>,
    characteristic: Characteristic<[u8]>,
    listener: NotificationListener<'a, GATT_CLIENT_NOTIFICATION_MTU>,
    att_mtu: u16,
}

impl<'a, C: Controller, P: PacketPool, const MAX_SERVICES: usize>
    TroubleCentralLink<'a, C, P, MAX_SERVICES>
{
    /// Discover the `0x2446` OpenDisplay primary service and command characteristic,
    /// enable CCCD notifications, and capture the negotiated ATT MTU.
    pub async fn discover_and_subscribe(
        client: &'a GattClient<'a, C, P, MAX_SERVICES>,
        conn: &Connection<'_, P>,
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
            characteristic,
            listener,
            att_mtu: conn.att_mtu(),
        })
    }

    /// Update the cached ATT MTU after an MTU exchange completes.
    pub fn set_att_mtu(&mut self, att_mtu: u16) {
        self.att_mtu = att_mtu;
    }
}

impl<C: Controller, P: PacketPool, const MAX_SERVICES: usize> CentralLink
    for TroubleCentralLink<'_, C, P, MAX_SERVICES>
where
    C::Error: core::fmt::Debug,
{
    type Error = TroubleCentralError<C::Error>;

    fn att_mtu(&self) -> u16 {
        self.att_mtu
    }

    async fn write(&mut self, data: &[u8], with_response: bool) -> Result<(), Self::Error> {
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
        let notif = self.listener.next().await;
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
}
