#![no_std]

//! Shared ESP32 platform layer for OpenDisplay devices (`od-esp32`).

pub mod power {
    use esp_hal::gpio::{Level, Output, OutputConfig, OutputPin};

    /// Drive and hold a MOSFET power-latch pin HIGH immediately at boot
    /// (`OD_DEVICE_FLAG_PWR_LATCH` on `pwr_pin_2`).
    pub fn hold_power_latch<'d>(pin: impl OutputPin + 'd) -> Output<'d> {
        Output::new(pin, Level::High, OutputConfig::default())
    }

    /// Configure a `SystemConfig.sleep_hold_pins` output HIGH while awake.
    pub fn park_pin_high<'d>(pin: impl OutputPin + 'd) -> Output<'d> {
        Output::new(pin, Level::High, OutputConfig::default())
    }

    /// Configure a `SystemConfig.sleep_hold_pins` output LOW while awake.
    pub fn park_pin_low<'d>(pin: impl OutputPin + 'd) -> Output<'d> {
        Output::new(pin, Level::Low, OutputConfig::default())
    }
}

pub mod ble {
    use esp_hal::peripherals::BT;
    use esp_radio::ble::controller::{BleConnector, BleInitError};
    use od_device_ble::ExternalController;

    /// Initialize the shared `trouble-host` BLE controller for ESP32.
    pub fn init_ble_controller<'d>(
        bt: BT<'d>,
    ) -> Result<ExternalController<BleConnector<'d>, 20>, BleInitError> {
        let connector = BleConnector::new(bt, Default::default())?;
        Ok(ExternalController::new(connector))
    }
}
