use embassy_futures::join::join;
use od_device::{DeviceCore, DisplayConfiguration};
use od_proto::generated::wire_constants as wire;
use trouble_host::prelude::*;

#[gatt_server]
struct Server {
    display: DisplayService,
}

#[gatt_service(uuid = "2446")]
struct DisplayService {
    #[characteristic(uuid = "2446", write, write_without_response, notify)]
    command: heapless::Vec<u8, 244>,
}

pub async fn run<C: Controller>(controller: C) {
    let mut resources: HostResources<_, DefaultPacketPool, 1, 2> = HostResources::new();
    let stack = trouble_host::new(controller, &mut resources).build();
    let mut runner = stack.runner();
    let mut peripheral = stack.peripheral();
    let server = Server::new_with_config(GapConfig::Peripheral(PeripheralConfig {
        name: "OD-demo",
        appearance: &appearance::power_device::GENERIC_POWER_DEVICE,
    }))
    .unwrap();
    let _ = join(runner.run(), async {
        loop {
            let mut adv = [0; 31];
            let len = AdStructure::encode_slice(
                &[
                    AdStructure::Flags(LE_GENERAL_DISCOVERABLE | BR_EDR_NOT_SUPPORTED),
                    AdStructure::ManufacturerSpecificData {
                        company_identifier: od_proto::identity::MANUFACTURER_ID,
                        payload: &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 80, 0, 0],
                    },
                    AdStructure::CompleteLocalName(b"OD-demo"),
                ],
                &mut adv,
            )
            .unwrap();
            let advertiser = peripheral
                .advertise(
                    &Default::default(),
                    Advertisement::ConnectableScannableUndirected {
                        adv_data: &adv[..len],
                        scan_data: &[],
                    },
                )
                .await
                .unwrap();
            esp_println::println!("OpenDisplay demo advertising 9x3 monochrome");
            let conn = advertiser
                .accept()
                .await
                .unwrap()
                .with_attribute_server(&server)
                .unwrap();
            // Board-specific configuration is injected into the shared device core.
            let mut device = DeviceCore::<6>::new(DisplayConfiguration {
                width: 9,
                height: 3,
                color_scheme: wire::ColorScheme::Mono as u8,
            })
            .unwrap();
            loop {
                match conn.next().await {
                    GattConnectionEvent::Disconnected { .. } => break,
                    GattConnectionEvent::Gatt {
                        event: GattEvent::Write(event),
                    } if event.handle() == server.display.command.handle => {
                        let mut response = [wire::RESP_NACK as u8, 0];
                        let mut complete = false;
                        let mut respond = false;
                        event.with_data(|_, data| {
                            respond = data.len() >= 2;
                            if let Ok(result) = device.on_request(data) {
                                response = result.response;
                                complete = result.image_complete;
                            }
                        });
                        if let Ok(reply) = event.accept_unprocessed() {
                            reply.send().await;
                        }
                        if respond {
                            let _ = server
                                .display
                                .command
                                .notify_raw(&conn, &response, false)
                                .await;
                        }
                        if complete {
                            let mut pixels = [0u8; 27];
                            let count = device.render_mono(&mut pixels).unwrap();
                            esp_println::println!("received packed bytes: {:02x?}", device.image());
                            for row in pixels[..count].chunks(9) {
                                for pixel in row {
                                    esp_println::print!("{}", if *pixel == 0 { '#' } else { '.' });
                                }
                                esp_println::println!();
                            }
                            let _ = server
                                .display
                                .command
                                .notify_raw(
                                    &conn,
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
    })
    .await;
}
