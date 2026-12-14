use od_device::{DeviceLogger, DisplayConfiguration};
use od_proto::generated::wire_constants as wire;
use od_proto::identity::FirmwareTarget;

const CONFIGURATION: od_device_ble::ApplicationConfiguration<'static> =
    od_device_ble::ApplicationConfiguration {
        name: "OD-nRF52",
        display: DisplayConfiguration {
            width: 9,
            height: 3,
            color_scheme: wire::ColorScheme::Mono as u8,
            supports_partial: false,
        },
        target: FirmwareTarget::Nrf52840,
        panel_ic_type: 0,
        board: None,
        config_blob: &[],
    };
const FRAME_CAPACITY: usize = 6;

#[derive(Clone, Copy)]
struct Logger;

impl DeviceLogger for Logger {
    fn image_chunk(&mut self, offset: usize, packed: &[u8], _display: DisplayConfiguration) {
        defmt::info!("received offset={} bytes={=[u8]:x}", offset, packed);
    }

    fn image_complete(&mut self, _display: DisplayConfiguration) {
        defmt::info!("image stream complete");
    }
}

pub async fn run<C: od_device_ble::Controller>(controller: C) {
    od_device_ble::run::<FRAME_CAPACITY, _, _>(controller, CONFIGURATION, Logger)
        .await;
}
