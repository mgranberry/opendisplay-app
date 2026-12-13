#![no_std]

//! Shared Trouble BLE application for the named device targets.

use core::cell::RefCell;
use embassy_futures::join::join;
use embassy_futures::select::{select, Either};
use embassy_time::{Duration, Instant, Timer};
use od_device::{
    DeviceError, DeviceLogger, DevicePacket, DeviceReply, DisplayConfiguration, SharedDevice,
};
use od_proto::generated::wire_constants as wire;
use trouble_host::prelude::*;

pub use trouble_host::prelude::{Controller, DefaultPacketPool, ExternalController, PacketPool};

const MAX_CONNECTIONS: usize = 1;
const MAX_BONDS: usize = 2;
const CHARACTERISTIC_CAPACITY: usize = 244;
/// Maximum interval without an accepted upload command or completed image.
const CONNECTION_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

#[gatt_server]
struct Server {
    display: DisplayService,
}

#[gatt_service(uuid = "2446")]
struct DisplayService {
    #[characteristic(uuid = "2446", write, write_without_response, notify)]
    command: heapless::Vec<u8, CHARACTERISTIC_CAPACITY>,
}

/// Device identity and display data injected by the platform application.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ApplicationConfiguration {
    pub name: &'static str,
    pub display: DisplayConfiguration,
}

/// Run the shared BLE peripheral application. Controller initialization,
/// interrupt wiring, and image logging remain owned by the platform crate.
pub async fn run<const FRAME: usize, const PIXELS: usize, C: Controller, L: DeviceLogger>(
    controller: C,
    config: ApplicationConfiguration,
    logger: L,
) {
    let mut resources: HostResources<DefaultPacketPool, MAX_CONNECTIONS, MAX_BONDS> =
        HostResources::new();
    let stack = trouble_host::new(controller, &mut resources).build();
    let mut runner = stack.runner();
    let mut peripheral = stack.peripheral();
    let server = Server::new_with_config(GapConfig::Peripheral(PeripheralConfig {
        name: config.name,
        appearance: &appearance::power_device::GENERIC_POWER_DEVICE,
    }))
    .unwrap();

    let device = RefCell::new(SharedDevice::<FRAME>::new(config.display).unwrap());
    let _ = join(runner.run(), async {
        loop {
            let mut advertisement = [0; 31];
            let advertisement_len = AdStructure::encode_slice(
                &[
                    AdStructure::Flags(LE_GENERAL_DISCOVERABLE | BR_EDR_NOT_SUPPORTED),
                    AdStructure::ManufacturerSpecificData {
                        company_identifier: od_proto::identity::MANUFACTURER_ID,
                        payload: &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 80, 0, 0],
                    },
                    AdStructure::CompleteLocalName(config.name.as_bytes()),
                ],
                &mut advertisement,
            )
            .unwrap();
            let advertiser = peripheral
                .advertise(
                    &Default::default(),
                    Advertisement::ConnectableScannableUndirected {
                        adv_data: &advertisement[..advertisement_len],
                        scan_data: &[],
                    },
                )
                .await
                .unwrap();
            let connection = advertiser
                .accept()
                .await
                .unwrap()
                .with_attribute_server(&server)
                .unwrap();
            serve_client::<_, FRAME, PIXELS>(
                connection,
                &server.display.command,
                config.display,
                &device,
                logger.clone(),
            )
            .await;
        }
    })
    .await;
}

/// One cooperative client future backed by a display-wide shared receiver.
/// Dropping the future retires its connection generation.
pub async fn serve_client<'stack, 'server, L, const FRAME: usize, const PIXELS: usize>(
    connection: GattConnection<'stack, 'server, DefaultPacketPool>,
    command: &'server Characteristic<heapless::Vec<u8, CHARACTERISTIC_CAPACITY>>,
    display: DisplayConfiguration,
    device: &RefCell<SharedDevice<FRAME>>,
    mut logger: L,
) where
    L: DeviceLogger,
{
    let command_handle = command.handle;
    let Ok(client) = Client::connect(device) else {
        connection.raw().disconnect();
        return;
    };
    let mut pixels = [0; PIXELS];
    let mut deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
    loop {
        if Instant::now() >= deadline {
            connection.raw().disconnect();
            break;
        }
        let event = match select(connection.next(), Timer::at(deadline)).await {
            Either::First(event) => event,
            Either::Second(()) => {
                connection.raw().disconnect();
                break;
            }
        };
        match event {
            GattConnectionEvent::Disconnected { .. } => break,
            GattConnectionEvent::Gatt {
                event: GattEvent::Write(event),
            } if event.handle() == command_handle => {
                let mut response = [wire::RESP_NACK as u8, 0];
                let mut packet = None;
                let mut has_command = false;
                event.with_data(|_, data| {
                    if data.len() >= 2 {
                        has_command = true;
                        response[1] = data[1];
                        packet = DevicePacket::copy_from(data).ok();
                    }
                });
                if let Ok(reply) = event.accept_unprocessed() {
                    if matches!(
                        select(reply.send(), Timer::at(deadline)).await,
                        Either::Second(())
                    ) {
                        connection.raw().disconnect();
                        break;
                    }
                }
                let mut complete = false;
                if let Some(packet) = packet {
                    if let Ok(result) = client.process_packet(packet) {
                        response = result.response;
                        complete = result.image_complete;
                        if response[0] == wire::RESP_ACK as u8 {
                            deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
                        }
                    }
                }
                if has_command
                    && !matches!(
                        select(
                            command.notify_raw(&connection, &response, false),
                            Timer::at(deadline)
                        )
                        .await,
                        Either::First(Ok(()))
                    )
                {
                    connection.raw().disconnect();
                    break;
                }
                if complete {
                    {
                        let device = client.device.borrow();
                        let count = device.render_mono(&mut pixels).unwrap();
                        logger.image_received(device.image(), &pixels[..count], display);
                    }
                    let refresh = command.notify_raw(
                        &connection,
                        &[
                            wire::RESP_ACK as u8,
                            wire::RESP_DIRECT_WRITE_REFRESH_SUCCESS as u8,
                        ],
                        false,
                    );
                    if !matches!(
                        select(refresh, Timer::at(deadline)).await,
                        Either::First(Ok(()))
                    ) {
                        connection.raw().disconnect();
                        break;
                    }
                }
            }
            GattConnectionEvent::Gatt { event } => {
                if let Ok(reply) = event.accept() {
                    if matches!(
                        select(reply.send(), Timer::at(deadline)).await,
                        Either::Second(())
                    ) {
                        connection.raw().disconnect();
                        break;
                    }
                }
            }
            _ => {}
        }
    }
}

/// Transport-independent connection boundary. The generation is captured when
/// the connection is accepted and travels with every request.
struct Client<'a, const FRAME: usize> {
    device: &'a RefCell<SharedDevice<FRAME>>,
    generation: u32,
}

impl<'a, const FRAME: usize> Client<'a, FRAME> {
    fn connect(device: &'a RefCell<SharedDevice<FRAME>>) -> Result<Self, DeviceError> {
        let generation = device.borrow_mut().connect()?;
        Ok(Self { device, generation })
    }

    fn process_packet(&self, packet: DevicePacket) -> Result<DeviceReply, DeviceError> {
        self.device
            .borrow_mut()
            .on_request(self.generation, packet.as_slice())
    }
}

impl<const FRAME: usize> Drop for Client<'_, FRAME> {
    fn drop(&mut self) {
        self.device.borrow_mut().disconnect(self.generation);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_clients_share_receiver_and_retired_generation_is_rejected() {
        let display = DisplayConfiguration {
            width: 9,
            height: 3,
            color_scheme: wire::ColorScheme::Mono as u8,
        };
        let device = RefCell::new(SharedDevice::<6>::new(display).unwrap());
        let a = Client::connect(&device).unwrap();
        let b = Client::connect(&device).unwrap();
        let start = [0, wire::CMD_DIRECT_WRITE_START as u8];
        let data = wire::CMD_DIRECT_WRITE_DATA as u8;
        let end = [0, wire::CMD_DIRECT_WRITE_END as u8];
        let send = |client: &Client<'_, 6>, bytes: &[u8]| {
            client
                .process_packet(DevicePacket::copy_from(bytes).unwrap())
                .unwrap()
        };
        assert_eq!(send(&a, &start).response[0], wire::RESP_ACK as u8);
        send(&a, &[0, data, 1, 2, 3]);
        assert_eq!(send(&b, &start).response[0], wire::RESP_NACK as u8);
        assert_eq!(send(&b, &[0, data, 9]).response[0], wire::RESP_NACK as u8);
        assert_eq!(send(&b, &end).response[0], wire::RESP_NACK as u8);
        send(&a, &[0, data, 4, 5, 6]);
        assert!(send(&a, &end).image_complete);
        assert_eq!(device.borrow().image(), &[1, 2, 3, 4, 5, 6]);
        assert_eq!(send(&a, &start).response[0], wire::RESP_ACK as u8);
        send(&a, &[0, data, 99, 98, 97]);
        let retired = a.generation;
        drop(a);
        assert_eq!(
            device.borrow_mut().on_request(retired, &start),
            Err(DeviceError::RetiredConnection)
        );
        let replacement = Client::connect(&device).unwrap();
        assert_ne!(retired, replacement.generation);
        assert_eq!(send(&replacement, &start).response[0], wire::RESP_ACK as u8);
        assert_eq!(
            device.borrow_mut().on_request(retired, &[0, data, 9]),
            Err(DeviceError::RetiredConnection)
        );
        send(&replacement, &[0, data, 6, 5, 4, 3, 2, 1]);
        assert!(send(&replacement, &end).image_complete);
        assert_eq!(device.borrow().image(), &[6, 5, 4, 3, 2, 1]);
    }
}
