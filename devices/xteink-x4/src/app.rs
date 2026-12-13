use od_device::{DeviceLogger, DisplayConfiguration};
use od_proto::generated::wire_constants as wire;

const CONFIGURATION: od_device_ble::ApplicationConfiguration =
    od_device_ble::ApplicationConfiguration {
        name: "OD-X4",
        display: DisplayConfiguration {
            width: 9,
            height: 3,
            color_scheme: wire::ColorScheme::Mono as u8,
        },
    };
const FRAME_CAPACITY: usize = 6;
const PIXEL_CAPACITY: usize = 27;

#[derive(Clone, Copy)]
struct Logger;

impl DeviceLogger for Logger {
    fn image_received(
        &mut self,
        packed: &[u8],
        pixels: &[u8],
        display: DisplayConfiguration,
    ) {
        esp_println::println!("received packed bytes: {:02x?}", packed);
        for row in pixels.chunks(usize::from(display.width)) {
            for pixel in row {
                esp_println::print!("{}", if *pixel == 0 { '#' } else { '.' });
            }
            esp_println::println!();
        }
    }
}

pub async fn run<C: od_device_ble::Controller>(controller: C) {
    od_device_ble::run::<FRAME_CAPACITY, PIXEL_CAPACITY, _, _>(controller, CONFIGURATION, Logger)
        .await;
}
