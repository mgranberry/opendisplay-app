// Exercise the production board profile without pulling ARM HALs into host tests.
#[path = "../../../devices/nrf52/src/en04.rs"]
mod en04;

use od_device::board_config::BoardConfig;
use od_device::config::{DevicePowerConfig, ResolvedDisplayBus};
use od_device::generated::drive_presets::{
    DrivePreset, DrivePresetPacket, ALL_PRESETS, EP426_800X480,
};
use od_proto::config::{decode_config, ConfigError, FlexEnvelope, PacketReader};
use od_proto::generated::tlv_schema::{
    BinaryInputs, DisplayConfig, ManufacturerData, PowerOption, SystemConfig,
};

fn board(panel: &'static DrivePreset) -> BoardConfig {
    BoardConfig {
        system: SystemConfig::zeroed(),
        manufacturer: ManufacturerData::zeroed(),
        power: PowerOption::zeroed(),
        display: DisplayConfig::zeroed(),
        buttons: BinaryInputs::zeroed(),
        panel,
    }
}

#[test]
fn en04_matches_board_and_gen2_drive_contract() {
    let mut buf = [0; 2048];
    let len = en04::build_en04_config(&mut buf).unwrap();
    let blob = &buf[..len];
    let cfg = DevicePowerConfig::from_blob(blob);
    assert_eq!(cfg.device_flags, 3);
    assert_eq!([cfg.pwr_pin, cfg.pwr_pin_2, cfg.pwr_pin_3], [43, 255, 255]);
    assert_eq!(cfg.input_pins, [3, 28, 4, 255, 255, 255, 255, 255]);
    assert_eq!((cfg.input_is_used, cfg.input_invert), (7, 7));
    assert_eq!(
        (cfg.battery_sense_pin, cfg.battery_sense_enable_pin),
        (2, 5)
    );
    assert_eq!(cfg.voltage_scaling_factor, 706);
    let env = FlexEnvelope::parse(blob).unwrap();
    let panel = env.tlvs().get::<DisplayConfig>().unwrap().unwrap();
    assert_eq!(panel.panel_ic_type(), 0x003b);
    assert_eq!((panel.pixel_width(), panel.pixel_height()), (800, 480));
    assert_eq!(panel.transmission_modes(), 25);
    assert_eq!(panel.partial_update_support(), 2);
    assert_eq!(panel.full_update_mc(), 42);
    assert_eq!(
        [
            panel.reset_pin(),
            panel.busy_pin(),
            panel.dc_pin(),
            panel.cs_pin(),
            panel.data_pin(),
            panel.clk_pin()
        ],
        [15, 29, 31, 44, 47, 45]
    );
    let resolved =
        ResolvedDisplayBus::try_from_blob(blob, &[0, 1, 9, 10, 18], 47, 8_000_000).unwrap();
    assert!(resolved.from_config);
    assert_eq!(resolved.sck, en04::DEFAULT_DISPLAY_BUS.sck);
    assert_eq!(resolved.mosi, en04::DEFAULT_DISPLAY_BUS.mosi);
    assert_eq!(resolved.miso, en04::DEFAULT_DISPLAY_BUS.miso);
    assert_eq!(resolved.cs, en04::DEFAULT_DISPLAY_BUS.cs);
    assert_eq!(resolved.cs2, en04::DEFAULT_DISPLAY_BUS.cs2);
    assert_eq!(resolved.dc, en04::DEFAULT_DISPLAY_BUS.dc);
    assert_eq!(resolved.rst, en04::DEFAULT_DISPLAY_BUS.rst);
    assert_eq!(resolved.busy, en04::DEFAULT_DISPLAY_BUS.busy);
    assert_eq!(resolved.speed_hz, en04::DEFAULT_DISPLAY_BUS.speed_hz);
    let mut exact = vec![0; len];
    assert_eq!(en04::build_en04_config(&mut exact), Ok(len));
    assert_eq!(exact, blob);
    let mut short = vec![0xa5; len - 1];
    assert_eq!(
        en04::build_en04_config(&mut short),
        Err(ConfigError::BufferTooShort)
    );
    assert!(short.iter().all(|&b| b == 0xa5));
}

#[test]
fn generated_presets_preserve_every_drive_packet() {
    for &preset in ALL_PRESETS {
        let mut buf = [0; 4096];
        let len = board(preset)
            .encode::<4096>(&mut buf)
            .unwrap_or_else(|e| panic!("{} {e:?}", preset.name));
        let mut reader = PacketReader::new(decode_config(&buf[..len]).unwrap());
        for _ in 0..5 {
            assert_eq!(reader.next_packet().unwrap().unwrap().number, 0);
        }
        for expected in preset.packets {
            let actual = reader.next_packet().unwrap().unwrap();
            assert_eq!(actual.number, expected.number);
            assert_eq!(actual.id, expected.id);
            assert_eq!(actual.body, expected.body);
        }
        assert_eq!(reader.next_packet(), Ok(None));
    }
}

#[test]
fn scratch_and_wire_length_errors_leave_output_intact() {
    let mut buf = [0xa5; 1280];
    assert_eq!(
        board(&EP426_800X480).encode::<160>(&mut buf),
        Err(ConfigError::BufferTooShort)
    );
    assert_eq!(buf, [0xa5; 1280]);
    const OVERSIZED: DrivePreset = DrivePreset {
        packets: &[DrivePresetPacket {
            number: 1,
            id: 0xb1,
            body: &[0; 65536],
        }],
        ..EP426_800X480
    };
    assert_eq!(
        board(&OVERSIZED).encode::<1100>(&mut buf),
        Err(ConfigError::TooLarge)
    );
    assert_eq!(buf, [0xa5; 1280]);
    board(&EP426_800X480).encode::<1100>(&mut buf).unwrap();
}
