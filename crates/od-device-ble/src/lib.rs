#![no_std]

//! Shared Trouble BLE application for the named device targets.

use embassy_futures::join::join;
use od_device::{DeviceCore, DeviceLogger, DevicePacket, DeviceProtocol, DisplayConfiguration};
use od_proto::generated::wire_constants as wire;
use trouble_host::prelude::*;

pub use trouble_host::prelude::{Controller, DefaultPacketPool, ExternalController, PacketPool};

const MAX_CONNECTIONS: usize = 1;
const MAX_BONDS: usize = 2;
const CHARACTERISTIC_CAPACITY: usize = 244;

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
                logger.clone(),
            )
            .await;
        }
    })
    .await;
}

/// One owned cooperative client future. A scheduler may run up to its
/// connection capacity concurrently; packet and protocol state are private to
/// this client and released when it disconnects.
pub async fn serve_client<'stack, 'server, L, const FRAME: usize, const PIXELS: usize>(
    connection: GattConnection<'stack, 'server, DefaultPacketPool>,
    command: &'server Characteristic<heapless::Vec<u8, CHARACTERISTIC_CAPACITY>>,
    display: DisplayConfiguration,
    mut logger: L,
) where
    L: DeviceLogger,
{
    let command_handle = command.handle;
    let mut device = DeviceCore::<FRAME>::new(display).unwrap();
    let mut pixels = [0; PIXELS];
    loop {
        match connection.next().await {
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
                    reply.send().await;
                }
                let mut complete = false;
                if let Some(packet) = packet {
                    if let Ok(result) = device.process_packet(packet).await {
                        response = result.response;
                        complete = result.image_complete;
                    }
                }
                if has_command {
                    let _ = command.notify_raw(&connection, &response, false).await;
                }
                if complete {
                    let count = device.render_mono(&mut pixels).unwrap();
                    logger.image_received(device.image(), &pixels[..count], display);
                    let _ = command
                        .notify_raw(
                            &connection,
                            &[
                                wire::RESP_ACK as u8,
                                wire::RESP_DIRECT_WRITE_REFRESH_SUCCESS as u8,
                            ],
                            false,
                        )
                        .await;
                }
            }
            GattConnectionEvent::Gatt { event } => {
                if let Ok(reply) = event.accept() {
                    reply.send().await;
                }
            }
            _ => {}
        }
    }
}
