use od_device::{DeviceLogger, DisplayConfiguration};
use od_proto::generated::wire_constants as wire;

const CONFIGURATION: od_device_ble::ApplicationConfiguration =
    od_device_ble::ApplicationConfiguration {
        name: "OD-nRF52",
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
        _display: DisplayConfiguration,
    ) {
        defmt::info!("received bytes={=[u8]:x} pixels={=[u8]}", packed, pixels);
    }
}

pub async fn run<C: od_device_ble::Controller>(controller: C) {
    od_device_ble::run::<FRAME_CAPACITY, PIXEL_CAPACITY, _, _>(controller, CONFIGURATION, Logger)
        .await;
}
