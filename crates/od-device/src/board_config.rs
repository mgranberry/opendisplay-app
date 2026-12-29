//! Factory Flex config shared by boards with one generated drive preset.
use crate::generated::drive_presets::DrivePreset;
use od_proto::config::{
    encode_config_in_place, ConfigError, ConfigWriter, FlexFraming, TlvFraming, CONFIG_CRC_LEN,
    CONFIG_HEADER_LEN, LENGTH_PREFIXED_PACKET_ID,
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
    /// Preflight packet order and exact payload length before touching `out`.
    fn preflight_payload_len(&self) -> Result<usize, ConfigError> {
        let mut payload_len = (2 + SystemConfig::<()>::HEAD_LEN)
            + (2 + ManufacturerData::<()>::HEAD_LEN)
            + (2 + PowerOption::<()>::HEAD_LEN)
            + (2 + DisplayConfig::<()>::HEAD_LEN)
            + (2 + BinaryInputs::<()>::HEAD_LEN);
        for packet in self.panel.packets {
            if packet.id < LENGTH_PREFIXED_PACKET_ID {
                return Err(ConfigError::InvalidPacketOrder);
            }
            let _ = u16::try_from(packet.body.len()).map_err(|_| ConfigError::TooLarge)?;
            payload_len = payload_len
                .checked_add(4)
                .and_then(|n| n.checked_add(packet.body.len()))
                .ok_or(ConfigError::TooLarge)?;
        }
        Ok(payload_len)
    }

    /// Encode directly into `out` with zero stack staging buffer. Preflights
    /// packet order and full capacity (including header and CRC) before mutating
    /// `out` so failures leave `out` completely untouched.
    pub fn encode_into(mut self, out: &mut [u8]) -> Result<usize, ConfigError> {
        let payload_len = self.preflight_payload_len()?;
        let total_len = CONFIG_HEADER_LEN
            .checked_add(payload_len)
            .and_then(|n| n.checked_add(CONFIG_CRC_LEN))
            .ok_or(ConfigError::TooLarge)?;
        if total_len > ConfigWriter::MAX_SIZE {
            return Err(ConfigError::TooLarge);
        }
        if total_len > out.len() {
            return Err(ConfigError::BufferTooShort);
        }

        self.display.set_panel_ic_type(self.panel.panel_ic_type);
        self.display.set_pixel_width(self.panel.width);
        self.display.set_pixel_height(self.panel.height);
        let packets = &mut out[CONFIG_HEADER_LEN..CONFIG_HEADER_LEN + payload_len];
        let mut pos = 0;
        pos += FlexFraming::write_record(&mut packets[pos..], 0, &self.system)?;
        pos += FlexFraming::write_record(&mut packets[pos..], 0, &self.manufacturer)?;
        pos += FlexFraming::write_record(&mut packets[pos..], 0, &self.power)?;
        pos += FlexFraming::write_record(&mut packets[pos..], 0, &self.display)?;
        pos += FlexFraming::write_record(&mut packets[pos..], 0, &self.buttons)?;
        let mut drive = WireWriter::new(&mut packets[pos..]);
        for packet in self.panel.packets {
            let len = u16::try_from(packet.body.len()).map_err(|_| ConfigError::TooLarge)?;
            drive
                .write(&[packet.number, packet.id])
                .and_then(|_| drive.u16_le(len))
                .and_then(|_| drive.write(packet.body))
                .map_err(|_| ConfigError::BufferTooShort)?;
        }
        pos += drive.written().len();
        encode_config_in_place(pos, out)
    }

    /// Backwards-compatible wrapper enforcing the `N`-byte payload ceiling
    /// without allocating an `[0u8; N]` staging array on the stack.
    pub fn encode<const N: usize>(self, out: &mut [u8]) -> Result<usize, ConfigError> {
        if self.preflight_payload_len()? > N {
            return Err(ConfigError::BufferTooShort);
        }
        self.encode_into(out)
    }
}
