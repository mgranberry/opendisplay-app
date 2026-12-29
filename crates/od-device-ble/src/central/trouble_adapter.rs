//! `trouble-host 0.8.0` GATT central adapter implementing [`CentralLink`] (`OD-105`).

use crate::central::link::{CentralLink, TryNotification};
use crate::OPENDISPLAY_BLE_SERVICE_UUID_16;
use core::cell::{RefCell, UnsafeCell};
use embassy_futures::select::{select, Either};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::blocking_mutex::Mutex;
use trouble_host::config::{
    GATT_CLIENT_NOTIFICATION_MTU, GATT_CLIENT_NOTIFICATION_QUEUE_SIZE, L2CAP_RX_QUEUE_SIZE,
};
use trouble_host::gatt::{GattClient, NotificationListener};
use trouble_host::prelude::*;
use trouble_host::{Packet, PacketPool};

/// Minimum packet pool capacity required by [`TroubleCentralLink`] so `Host::handle_acl()`
/// can buffer a full 4,000-byte OpenDisplay config burst (42 notifications) plus TX/control
/// PDUs without hitting `Error::OutOfMemory` on `P::allocate()`.
pub const MIN_CENTRAL_PACKET_POOL_SIZE: usize = 64;

/// MTU for [`CentralPacketPool`], matching `trouble-host`'s `default-packet-pool-mtu-251`.
pub const CENTRAL_PACKET_POOL_MTU: usize = 251;

/// Compile-time guards ensuring BOTH TrouBLE's upstream GATT client ingress queue
/// (`L2CAP_RX_QUEUE_SIZE`, default 8) and downstream notification queue
/// (`GATT_CLIENT_NOTIFICATION_QUEUE_SIZE`, default 1) can absorb a full 4,000-byte
/// OpenDisplay config burst (42 notifications = 94 + 41 * 96 B) without dropping PDUs.
const _: () = assert!(L2CAP_RX_QUEUE_SIZE >= MIN_CENTRAL_PACKET_POOL_SIZE);
const _: () = assert!(GATT_CLIENT_NOTIFICATION_QUEUE_SIZE >= MIN_CENTRAL_PACKET_POOL_SIZE);

struct CentralPoolBuffers(
    UnsafeCell<[[u8; CENTRAL_PACKET_POOL_MTU]; MIN_CENTRAL_PACKET_POOL_SIZE]>,
);

// SAFETY: Exclusive access to slot `idx` is mediated by clearing bit `idx` in
// `CENTRAL_POOL_FREE_MASK` under `CriticalSectionRawMutex` before minting a
// `CentralPacket { idx }` and setting bit `idx` only in `CentralPacket::drop`.
unsafe impl Sync for CentralPoolBuffers {}

static CENTRAL_POOL_FREE_MASK: Mutex<CriticalSectionRawMutex, RefCell<u64>> =
    Mutex::new(RefCell::new(u64::MAX));
static CENTRAL_POOL_BUFFERS: CentralPoolBuffers = CentralPoolBuffers(UnsafeCell::new(
    [[0u8; CENTRAL_PACKET_POOL_MTU]; MIN_CENTRAL_PACKET_POOL_SIZE],
));

/// Dedicated 64-slot (`64 x 251 B`) `trouble-host` [`PacketPool`] for BLE central roles.
///
/// Peripheral-only builds keep `DefaultPacketPool` at 32 slots (`8 KiB`) and do not
/// compile or link this pool unless the `central` feature is enabled.
pub struct CentralPacketPool;

/// Packet buffer leased from [`CentralPacketPool`].
pub struct CentralPacket {
    idx: u8,
}

impl Packet for CentralPacket {}

impl AsRef<[u8]> for CentralPacket {
    fn as_ref(&self) -> &[u8] {
        // SAFETY: Bit `self.idx` is cleared in `CENTRAL_POOL_FREE_MASK` for the
        // entire lifetime of `self`, so no other handle can access this slot.
        unsafe { &(*CENTRAL_POOL_BUFFERS.0.get())[usize::from(self.idx)] }
    }
}

impl AsMut<[u8]> for CentralPacket {
    fn as_mut(&mut self) -> &mut [u8] {
        // SAFETY: Bit `self.idx` is cleared in `CENTRAL_POOL_FREE_MASK` for the
        // entire lifetime of `self`, and `&mut self` guarantees unique access.
        unsafe { &mut (*CENTRAL_POOL_BUFFERS.0.get())[usize::from(self.idx)] }
    }
}

impl Drop for CentralPacket {
    fn drop(&mut self) {
        CENTRAL_POOL_FREE_MASK.lock(|mask| {
            *mask.borrow_mut() |= 1u64 << self.idx;
        });
    }
}

impl PacketPool for CentralPacketPool {
    type Packet = CentralPacket;
    const MTU: usize = CENTRAL_PACKET_POOL_MTU;

    fn capacity() -> usize {
        MIN_CENTRAL_PACKET_POOL_SIZE
    }

    fn allocate() -> Option<Self::Packet> {
        CENTRAL_POOL_FREE_MASK.lock(|mask| {
            let mut free = mask.borrow_mut();
            if *free == 0 {
                return None;
            }
            let idx = free.trailing_zeros() as u8;
            *free &= !(1u64 << idx);
            Some(CentralPacket { idx })
        })
    }
}

/// Errors returned while discovering, subscribing, or exchanging frames via `trouble-host`.
#[derive(Debug)]
pub enum TroubleCentralError<E> {
    Host(BleHostError<E>),
    ServiceNotFound,
    CharacteristicNotFound,
    /// Caller's `PacketPool` has fewer than [`MIN_CENTRAL_PACKET_POOL_SIZE`] (64) slots.
    PacketPoolTooSmall {
        cap: usize,
        min: usize,
    },
    NotificationTooLarge {
        len: usize,
        cap: usize,
    },
    /// One or more GATT notifications were evicted before the central drained them.
    NotificationLagged {
        missed: u64,
    },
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
    ///
    /// Rejects packet pools with fewer than [`MIN_CENTRAL_PACKET_POOL_SIZE`] (64) slots
    /// so `Host::handle_acl()` cannot drop notifications mid-burst; use
    /// [`CentralPacketPool`] for BLE central stacks.
    pub async fn discover_and_subscribe(
        client: &'a GattClient<'a, C, P, MAX_SERVICES>,
        conn: &'a Connection<'a, P>,
    ) -> Result<Self, TroubleCentralError<C::Error>> {
        if P::capacity() < MIN_CENTRAL_PACKET_POOL_SIZE {
            return Err(TroubleCentralError::PacketPoolTooSmall {
                cap: P::capacity(),
                min: MIN_CENTRAL_PACKET_POOL_SIZE,
            });
        }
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
            self.listener.next_checked(),
            wait_for_connection_disconnect(self.conn),
        )
        .await
        {
            Either::First(Ok(notif)) => {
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
            Either::First(Err(missed)) => Err(TroubleCentralError::NotificationLagged { missed }),
            Either::Second(()) => Ok(None),
        }
    }

    fn try_next_notification(&mut self, out: &mut [u8]) -> Result<TryNotification, Self::Error> {
        if !self.conn.is_connected() {
            return Ok(TryNotification::Disconnected);
        }
        match self.listener.try_next_checked() {
            Some(Ok(notif)) => {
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
            Some(Err(missed)) => Err(TroubleCentralError::NotificationLagged { missed }),
            None => Ok(TryNotification::Empty),
        }
    }
}
