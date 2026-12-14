#![no_std]

//! Shared Trouble BLE application for the named device targets.

use core::cell::RefCell;
use embassy_futures::join::join;
use embassy_futures::select::{select, Either};
use embassy_time::{Duration, Instant, Timer};
use od_device::{
    DeviceError, DeviceLogger, DevicePacket, DeviceReply, DisplayConfiguration, SharedDevice,
    MAX_DEVICE_REPLY_LEN,
};
use od_proto::config_read::{FIRST_DATA_LEN, NEXT_DATA_LEN};
use od_proto::generated::wire_constants as wire;
use od_proto::identity::{DeviceIdentity, DisplayIdentity, FirmwareTarget, IdentityTail};
use od_proto::response::{ConfigReadChunk, EncodeError, ResponseEncoder};
use trouble_host::prelude::*;

pub use trouble_host::prelude::{Controller, DefaultPacketPool, ExternalController, PacketPool};

const MAX_CONNECTIONS: usize = 1;
const MAX_BONDS: usize = 2;
const CHARACTERISTIC_CAPACITY: usize = 244;
const OPENDISPLAY_BLE_SERVICE_UUID_16: u16 = 0x2446;
const MAX_PROBE_REPLY_LEN: usize = 128;
const MAX_CONFIG_CHUNK_FRAME_LEN: usize = 6 + NEXT_DATA_LEN;
const FW_VERSION_MAJOR: u8 = 3;
const FW_VERSION_MINOR: u8 = 0;
const FW_VERSION_SHA: &[u8] = b"rodie-0.1.0";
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
pub struct ApplicationConfiguration<'a> {
    pub name: &'static str,
    pub display: DisplayConfiguration,
    pub target: FirmwareTarget,
    pub panel_ic_type: u16,
    pub board: Option<&'static str>,
    pub config_blob: &'a [u8],
}

/// Encode `CMD_READ_IDENT` (`0x0046`) reply for the configured device.
pub fn encode_ident_reply(
    config: &ApplicationConfiguration<'_>,
    out: &mut [u8],
) -> Result<usize, EncodeError> {
    let displays = [DisplayIdentity {
        panel_ic_type: config.panel_ic_type,
        pixel_width: config.display.width,
        pixel_height: config.display.height,
        color_scheme: config.display.color_scheme,
    }];
    let ident = DeviceIdentity::new(
        wire::OD_PROTOCOL_VERSION_MINOR as u8,
        config.target,
        &displays,
        Some(IdentityTail {
            flags: 0,
            max_config: 4096,
            max_seq_steps: 0,
            escapes: 0,
            board: config.board,
            extra: &[],
        }),
    )
    .map_err(|_| EncodeError::InvalidParameter)?;
    ResponseEncoder::encode_read_ident(&ident, out)
}

/// Encode `CMD_FIRMWARE_VERSION` (`0x0043`) reply.
pub fn encode_fw_version_reply(out: &mut [u8]) -> Result<usize, EncodeError> {
    let needed = 5 + FW_VERSION_SHA.len();
    let slot = out.get_mut(..needed).ok_or(EncodeError::BufferTooShort)?;
    slot[0] = wire::RESP_ACK as u8;
    slot[1] = wire::CMD_FIRMWARE_VERSION as u8;
    slot[2] = FW_VERSION_MAJOR;
    slot[3] = FW_VERSION_MINOR;
    slot[4] = FW_VERSION_SHA.len() as u8;
    slot[5..needed].copy_from_slice(FW_VERSION_SHA);
    Ok(needed)
}

/// Number of `CMD_CONFIG_READ` (`0x0040`) notification chunks required for `blob_len`.
pub const fn config_read_chunk_count(blob_len: usize) -> u16 {
    if blob_len <= FIRST_DATA_LEN {
        return 1;
    }
    1 + (blob_len - FIRST_DATA_LEN).div_ceil(NEXT_DATA_LEN) as u16
}

/// Encode one `CMD_CONFIG_READ` (`0x0040`) notification chunk from `blob`.
pub fn encode_config_chunk(
    blob: &[u8],
    chunk_index: u16,
    out: &mut [u8],
) -> Result<usize, EncodeError> {
    if chunk_index == 0 {
        let total = u16::try_from(blob.len()).map_err(|_| EncodeError::InvalidParameter)?;
        let end = blob.len().min(FIRST_DATA_LEN);
        return ResponseEncoder::encode_config_read_chunk(
            ConfigReadChunk {
                chunk_index: 0,
                total_len: Some(total),
                data: &blob[..end],
            },
            out,
        );
    }
    let start = FIRST_DATA_LEN + usize::from(chunk_index - 1) * NEXT_DATA_LEN;
    if start >= blob.len() {
        return Err(EncodeError::InvalidParameter);
    }
    let end = (start + NEXT_DATA_LEN).min(blob.len());
    ResponseEncoder::encode_config_read_chunk(
        ConfigReadChunk {
            chunk_index,
            total_len: None,
            data: &blob[start..end],
        },
        out,
    )
}

/// Run the shared BLE peripheral application. Controller initialization,
/// interrupt wiring, and image logging remain owned by the platform crate.
pub async fn run<const FRAME: usize, C: Controller, L: DeviceLogger>(
    controller: C,
    config: ApplicationConfiguration<'_>,
    logger: L,
) {
    let mut resources: HostResources<DefaultPacketPool, MAX_CONNECTIONS, MAX_BONDS> =
        HostResources::new();
    let stack = trouble_host::new(controller, &mut resources).build();
    let mut runner = stack.runner();
    let mut peripheral = stack.peripheral();
    let Ok(server) = Server::new_with_config(GapConfig::Peripheral(PeripheralConfig {
        name: config.name,
        appearance: &appearance::power_device::GENERIC_POWER_DEVICE,
    })) else {
        return;
    };

    let Ok(shared_device) = SharedDevice::<FRAME>::new(config.display) else {
        return;
    };
    let device = RefCell::new(shared_device);
    let _ = join(runner.run(), async {
        loop {
            let mut advertisement = [0; 31];
            let adv_with_name = AdStructure::encode_slice(
                &[
                    AdStructure::Flags(LE_GENERAL_DISCOVERABLE | BR_EDR_NOT_SUPPORTED),
                    AdStructure::ManufacturerSpecificData {
                        company_identifier: od_proto::identity::MANUFACTURER_ID,
                        payload: &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 80, 0, 0],
                    },
                    AdStructure::CompleteLocalName(config.name.as_bytes()),
                ],
                &mut advertisement,
            );
            let advertisement_len = match adv_with_name {
                Ok(len) => len,
                Err(_) => AdStructure::encode_slice(
                    &[
                        AdStructure::Flags(LE_GENERAL_DISCOVERABLE | BR_EDR_NOT_SUPPORTED),
                        AdStructure::ManufacturerSpecificData {
                            company_identifier: od_proto::identity::MANUFACTURER_ID,
                            payload: &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 80, 0, 0],
                        },
                    ],
                    &mut advertisement,
                )
                .unwrap_or(0),
            };
            let mut scan_data = [0; 31];
            let scan_data_len = AdStructure::encode_slice(
                &[AdStructure::CompleteServiceUuids16(&[
                    OPENDISPLAY_BLE_SERVICE_UUID_16.to_le_bytes(),
                ])],
                &mut scan_data,
            )
            .unwrap_or(0);
            let Ok(advertiser) = peripheral
                .advertise(
                    &Default::default(),
                    Advertisement::ConnectableScannableUndirected {
                        adv_data: &advertisement[..advertisement_len],
                        scan_data: &scan_data[..scan_data_len],
                    },
                )
                .await
            else {
                Timer::after(Duration::from_millis(100)).await;
                continue;
            };
            let Ok(pending_conn) = advertiser.accept().await else {
                Timer::after(Duration::from_millis(100)).await;
                continue;
            };
            let Ok(connection) = pending_conn.with_attribute_server(&server) else {
                Timer::after(Duration::from_millis(100)).await;
                continue;
            };
            serve_client::<_, FRAME>(
                connection,
                &server.display.command,
                config,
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
pub async fn serve_client<'stack, 'server, L, const FRAME: usize>(
    connection: GattConnection<'stack, 'server, DefaultPacketPool>,
    command: &'server Characteristic<heapless::Vec<u8, CHARACTERISTIC_CAPACITY>>,
    config: ApplicationConfiguration<'_>,
    device: &RefCell<SharedDevice<FRAME>>,
    mut logger: L,
) where
    L: DeviceLogger,
{
    let display = config.display;
    let command_handle = command.handle;
    let Ok(client) = Client::connect(device) else {
        connection.raw().disconnect();
        return;
    };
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
                let mut response = [0u8; MAX_DEVICE_REPLY_LEN];
                response[0] = wire::RESP_NACK as u8;
                let mut response_len = 2usize;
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
                if let Some(pkt) = &packet {
                    let bytes = pkt.as_slice();
                    if bytes.len() == 2 && bytes[0] == 0 {
                        let cmd_lo = u32::from(bytes[1]);
                        if cmd_lo == wire::CMD_READ_IDENT {
                            let mut probe_buf = [0u8; MAX_PROBE_REPLY_LEN];
                            let send_slice = match encode_ident_reply(&config, &mut probe_buf) {
                                Ok(len) => &probe_buf[..len],
                                Err(_) => &[wire::RESP_NACK as u8, bytes[1]],
                            };
                            if !matches!(
                                select(
                                    command.notify_raw(&connection, send_slice, false),
                                    Timer::at(deadline)
                                )
                                .await,
                                Either::First(Ok(()))
                            ) {
                                connection.raw().disconnect();
                                break;
                            }
                            deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
                            continue;
                        }
                        if cmd_lo == wire::CMD_FIRMWARE_VERSION {
                            let mut probe_buf = [0u8; MAX_PROBE_REPLY_LEN];
                            let send_slice = match encode_fw_version_reply(&mut probe_buf) {
                                Ok(len) => &probe_buf[..len],
                                Err(_) => &[wire::RESP_NACK as u8, bytes[1]],
                            };
                            if !matches!(
                                select(
                                    command.notify_raw(&connection, send_slice, false),
                                    Timer::at(deadline)
                                )
                                .await,
                                Either::First(Ok(()))
                            ) {
                                connection.raw().disconnect();
                                break;
                            }
                            deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
                            continue;
                        }
                        if cmd_lo == wire::CMD_CONFIG_READ {
                            let chunks = config_read_chunk_count(config.config_blob.len());
                            let mut failed = false;
                            for chunk_index in 0..chunks {
                                let mut chunk_buf = [0u8; MAX_CONFIG_CHUNK_FRAME_LEN];
                                let send_slice = match encode_config_chunk(
                                    config.config_blob,
                                    chunk_index,
                                    &mut chunk_buf,
                                ) {
                                    Ok(len) => &chunk_buf[..len],
                                    Err(_) => &[wire::RESP_NACK as u8, bytes[1]],
                                };
                                if !matches!(
                                    select(
                                        command.notify_raw(&connection, send_slice, false),
                                        Timer::at(deadline)
                                    )
                                    .await,
                                    Either::First(Ok(()))
                                ) {
                                    failed = true;
                                    break;
                                }
                            }
                            if failed {
                                connection.raw().disconnect();
                                break;
                            }
                            deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
                            continue;
                        }
                    }
                }
                let mut refresh_pending = false;
                if let Some(packet) = packet {
                    if let Ok(result) =
                        client.process_packet_with_sink(&packet, |offset, packed| {
                            logger.image_chunk(offset as usize, packed, display);
                        })
                    {
                        let reply_bytes = result.response();
                        response_len = reply_bytes.len();
                        response[..response_len].copy_from_slice(reply_bytes);
                        refresh_pending = result.refresh_pending;
                        if result.is_ack() {
                            deadline = Instant::now() + CONNECTION_IDLE_TIMEOUT;
                        }
                    }
                }
                if has_command
                    && !matches!(
                        select(
                            command.notify_raw(&connection, &response[..response_len], false),
                            Timer::at(deadline)
                        )
                        .await,
                        Either::First(Ok(()))
                    )
                {
                    connection.raw().disconnect();
                    break;
                }
                if refresh_pending {
                    logger.image_complete(display);
                    if let Ok(refresh_reply) = client.complete_refresh(true) {
                        let refresh =
                            command.notify_raw(&connection, refresh_reply.response(), false);
                        if !matches!(
                            select(refresh, Timer::at(deadline)).await,
                            Either::First(Ok(()))
                        ) {
                            connection.raw().disconnect();
                            break;
                        }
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

    #[cfg(test)]
    fn process_packet(&self, packet: &DevicePacket) -> Result<DeviceReply, DeviceError> {
        self.device
            .borrow_mut()
            .on_request(self.generation, packet.as_slice())
    }

    fn process_packet_with_sink(
        &self,
        packet: &DevicePacket,
        sink: impl FnMut(u32, &[u8]),
    ) -> Result<DeviceReply, DeviceError> {
        self.device
            .borrow_mut()
            .on_request_with_sink(self.generation, packet.as_slice(), sink)
    }

    fn complete_refresh(&self, success: bool) -> Result<DeviceReply, DeviceError> {
        self.device
            .borrow_mut()
            .complete_refresh(self.generation, success)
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
                .process_packet(&DevicePacket::copy_from(bytes).unwrap())
                .unwrap()
        };
        assert!(send(&a, &start).is_ack());
        send(&a, &[0, data, 1, 2, 3]);
        assert!(!send(&b, &start).is_ack());
        assert!(!send(&b, &[0, data, 9]).is_ack());
        assert!(!send(&b, &end).is_ack());
        send(&a, &[0, data, 4, 5, 6]);
        assert!(send(&a, &end).refresh_pending);
        assert!(a.complete_refresh(true).unwrap().image_complete);

        assert!(send(&a, &start).is_ack());
        send(&a, &[0, data, 99, 98, 97]);
        let retired = a.generation;
        drop(a);
        assert_eq!(
            device.borrow_mut().on_request(retired, &start),
            Err(DeviceError::RetiredConnection)
        );
        let replacement = Client::connect(&device).unwrap();
        assert_ne!(retired, replacement.generation);
        assert!(send(&replacement, &start).is_ack());
        assert_eq!(
            device.borrow_mut().on_request(retired, &[0, data, 9]),
            Err(DeviceError::RetiredConnection)
        );
        send(&replacement, &[0, data, 6, 5, 4, 3, 2, 1]);
        assert!(send(&replacement, &end).refresh_pending);
        assert!(replacement.complete_refresh(true).unwrap().image_complete);

        // Partial START with partial disabled returns exact 3-byte FF 76 07.
        let partial_start = [
            0x00, 0x76, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x08, 0x00, 0x01,
        ];
        assert_eq!(
            send(&replacement, &partial_start).response(),
            &[0xFF, 0x76, 0x07]
        );

        // Premature END releases ownership so another client can acquire immediately.
        assert!(send(&replacement, &start).is_ack());
        assert!(!send(&replacement, &end).is_ack());
        assert!(send(&b, &start).is_ack());
    }

    #[test]
    fn ident_reply_round_trips_for_x4() {
        let cfg = ApplicationConfiguration {
            name: "OD-X4",
            display: DisplayConfiguration {
                width: 800,
                height: 480,
                color_scheme: wire::ColorScheme::Mono as u8,
            },
            target: FirmwareTarget::Esp32,
            panel_ic_type: 0x0027,
            board: Some("x4"),
            config_blob: &[],
        };
        let mut buf = [0u8; MAX_PROBE_REPLY_LEN];
        let len = encode_ident_reply(&cfg, &mut buf).unwrap();
        let decoded = DeviceIdentity::decode(&buf[..len]).unwrap();
        assert_eq!(decoded.target, FirmwareTarget::Esp32);
        assert_eq!(decoded.primary_panel(), Some((800, 480)));
        assert_eq!(decoded.displays()[0].panel_ic_type, 0x0027);
        assert_eq!(decoded.tail.unwrap().board, Some("x4"));
    }

    #[test]
    fn config_chunks_reassemble_via_config_reader() {
        let mut raw_packets = [0u8; 256];
        let mut pos = 0usize;
        // 0x01 SystemConfig (22B)
        raw_packets[pos] = 0;
        raw_packets[pos + 1] = wire::OD_PKT_SYSTEM as u8;
        raw_packets[pos + 2] = wire::OD_IC_TYPE_ESP32C3 as u8;
        pos += 24;
        // 0x2C DataExtended (288B) -> total > 100B, spans multiple chunks
        let mut pkts = [0u8; 320];
        pkts[..pos].copy_from_slice(&raw_packets[..pos]);
        pkts[pos] = 0;
        pkts[pos + 1] = wire::OD_PKT_DATA_EXTENDED as u8;
        pos += 2 + 288;
        let mut blob = [0u8; 330];
        let blob_len = od_proto::config::encode_config(&pkts[..pos], &mut blob).unwrap();
        let blob = &blob[..blob_len];

        let mut storage = od_proto::config_read::ConfigReaderStorage::<512, 8>::new();
        let mut reader = storage.reader();
        let chunks = config_read_chunk_count(blob.len());
        assert!(chunks > 2);
        for idx in 0..chunks {
            let mut frame = [0u8; MAX_CONFIG_CHUNK_FRAME_LEN];
            let flen = encode_config_chunk(blob, idx, &mut frame).unwrap();
            let progress = reader.push(&frame[..flen]).unwrap();
            if idx + 1 == chunks {
                assert_eq!(progress, od_proto::config_read::ReadProgress::Complete);
            }
        }
        assert_eq!(reader.completed(), Some(blob));
    }
}
