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

#[derive(Clone, Copy)]
struct Logger;

impl DeviceLogger for Logger {
    fn image_chunk(&mut self, offset: usize, packed: &[u8], _display: DisplayConfiguration) {
        esp_println::println!("received offset {} bytes: {:02x?}", offset, packed);
    }

    fn image_complete(&mut self, _display: DisplayConfiguration) {
        esp_println::println!("image stream complete");
    }
}

pub async fn run<C: od_device_ble::Controller>(controller: C) {
    od_device_ble::run::<FRAME_CAPACITY, _, _>(controller, CONFIGURATION, Logger)
        .await;
}
