//! Factory Flex config shared by boards with one generated drive preset.
use crate::generated::drive_presets::DrivePreset;
use od_proto::config::{
    encode_config, ConfigError, FlexFraming, TlvFraming, LENGTH_PREFIXED_PACKET_ID,
};
use od_proto::generated::tlv_schema::{
    BinaryInputs, DisplayConfig, ManufacturerData, PowerOption, SystemConfig,
};
use od_proto::wire::WireWriter;

pub struct BoardConfig {
    pub system: SystemConfig,
    pub manufacturer: ManufacturerData,
    pub power: PowerOption,
    pub display: DisplayConfig,
    pub buttons: BinaryInputs,
    pub panel: &'static DrivePreset,
}

impl BoardConfig {
    /// Stage all records privately so a rejected preset or short output never
    /// publishes a partial config. Legacy instance numbers are zero. Drive
    /// records retain the instance numbers assigned by the preset.
    pub fn encode<const N: usize>(mut self, out: &mut [u8]) -> Result<usize, ConfigError> {
        self.display.set_panel_ic_type(self.panel.panel_ic_type);
        self.display.set_pixel_width(self.panel.width);
        self.display.set_pixel_height(self.panel.height);
        let mut packets = [0; N];
        let mut pos = 0;
        pos += FlexFraming::write_record(&mut packets[pos..], 0, &self.system)?;
        pos += FlexFraming::write_record(&mut packets[pos..], 0, &self.manufacturer)?;
        pos += FlexFraming::write_record(&mut packets[pos..], 0, &self.power)?;
        pos += FlexFraming::write_record(&mut packets[pos..], 0, &self.display)?;
        pos += FlexFraming::write_record(&mut packets[pos..], 0, &self.buttons)?;
        let mut drive = WireWriter::new(&mut packets[pos..]);
        for packet in self.panel.packets {
            if packet.id < LENGTH_PREFIXED_PACKET_ID {
                return Err(ConfigError::InvalidPacketOrder);
            }
            let len = u16::try_from(packet.body.len()).map_err(|_| ConfigError::TooLarge)?;
            drive
                .write(&[packet.number, packet.id])
                .and_then(|_| drive.u16_le(len))
                .and_then(|_| drive.write(packet.body))
                .map_err(|_| ConfigError::BufferTooShort)?;
        }
        pos += drive.written().len();
        encode_config(&packets[..pos], out)
    }
}
