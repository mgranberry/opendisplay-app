//! OpenDisplay discovery telemetry and device identity wire decoders.

use crate::generated::tlv_schema::SensorDataRef;
use crate::generated::wire_constants as wire;
use crate::response::{DecodeError, Response, ResponseDecoder, SessionPhase};
use crate::wire::{BufferTooShort, WireReader};

pub const MANUFACTURER_ID: u16 = 0x2446;
const MSD_DYNAMIC_DATA_LEN: usize = 11;
const LEGACY_MSD_LEN: usize = 11;
const V1_MSD_LEN: usize = 14;
const LEGACY_PREFIX: [u8; 7] = [0x02, 0x36, 0x00, 0x6c, 0x00, 0xc3, 0x01];
const BATTERY_HIGH_BIT: u8 = 1 << 0;
const REBOOT_FLAG: u8 = 1 << 1;
const CONNECTION_OR_CLAIM_FLAG: u8 = 1 << 2;
const SESSION_REQUIRED_FLAG: u8 = 1 << 3;
const LOOP_COUNTER_SHIFT: u8 = 4;
const MAX_COMMIT_LEN: usize = 40;
pub const MAX_DISPLAYS: usize = 4;
const SHT40_MSD_LEN: usize = 3;
const SHT40_DEFAULT_MSD_START: u8 = 7;
const SHT40_HUMIDITY_MASK: u32 = 0x03ff;
const SHT40_TEMPERATURE_MASK: u32 = 0x07ff;
const SHT40_TEMPERATURE_SHIFT: u32 = 10;
const SHT40_TEMPERATURE_BIAS_DECI_C: i16 = 400;
const SHT40_MAX_HUMIDITY_DECI_PERCENT: u16 = 1000;
const SHT40_MAX_TEMPERATURE_UNITS: u16 = 1650;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdentityError {
    Response(DecodeError),
    Refused,
    Truncated,
    InvalidLength,
    WrongManufacturer,
    InvalidLegacySignature,
    InvalidMsdHex,
    InvalidCommit,
    TooManyDisplays,
    InvalidBoardName,
}

impl From<BufferTooShort> for IdentityError {
    fn from(_: BufferTooShort) -> Self {
        Self::Truncated
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MsdFormat {
    Legacy,
    V1 {
        dynamic_data: [u8; MSD_DYNAMIC_DATA_LEN],
        flags: MsdFlags,
    },
}

/// Advertisement flags are advisory. In particular, older firmware may omit
/// the session-required bit even when authentication is needed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MsdFlags(u8);

impl MsdFlags {
    pub fn reboot_flag(self) -> bool {
        self.0 & REBOOT_FLAG != 0
    }

    /// Firmware 2.x name for the bit used by 3.x claim mode.
    pub fn connection_requested(self) -> bool {
        self.0 & CONNECTION_OR_CLAIM_FLAG != 0
    }

    pub fn claim_mode(self) -> bool {
        self.connection_requested()
    }

    pub fn session_required(self) -> bool {
        self.0 & SESSION_REQUIRED_FLAG != 0
    }
}

/// Volatile telemetry from BLE, LAN discovery, or READ_MSD.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ManufacturerData {
    pub format: MsdFormat,
    pub battery_mv: u16,
    /// Signed temperature in half-degree Celsius units.
    pub temperature_half_c: i16,
    pub loop_counter: u8,
}

/// Live SHT40-compatible reading in tenths, with no floating-point fields.
/// `temperature_deci_c = 234` means 23.4 °C; humidity `567` means 56.7 %.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SensorReading {
    pub instance_number: u8,
    pub sensor_type: wire::SensorType,
    pub temperature_deci_c: i16,
    pub humidity_deci_percent: u16,
}

impl ManufacturerData {
    /// Decode manufacturer bytes from a BLE API that provides the ID separately.
    pub fn decode(company_id: u16, payload: &[u8]) -> Result<Self, IdentityError> {
        if company_id != MANUFACTURER_ID {
            return Err(IdentityError::WrongManufacturer);
        }
        let mut reader = WireReader::new(payload);
        match payload.len() {
            LEGACY_MSD_LEN => {
                if reader.take(LEGACY_PREFIX.len())? != LEGACY_PREFIX {
                    return Err(IdentityError::InvalidLegacySignature);
                }
                Ok(Self {
                    format: MsdFormat::Legacy,
                    battery_mv: reader.u16_le()?,
                    temperature_half_c: i16::from(reader.u8()? as i8) * 2,
                    loop_counter: reader.u8()?,
                })
            }
            V1_MSD_LEN => {
                let dynamic_data = reader
                    .take(11)?
                    .try_into()
                    .map_err(|_| IdentityError::Truncated)?;
                let temperature_half_c = i16::from(reader.u8()?) - 80;
                let battery_low = u16::from(reader.u8()?);
                let status = reader.u8()?;
                let battery_high = u16::from(status & BATTERY_HIGH_BIT) << 8;
                Ok(Self {
                    format: MsdFormat::V1 {
                        dynamic_data,
                        flags: MsdFlags(status),
                    },
                    battery_mv: (battery_high | battery_low) * 10,
                    temperature_half_c,
                    loop_counter: status >> LOOP_COUNTER_SHIFT,
                })
            }
            0..LEGACY_MSD_LEN => Err(IdentityError::Truncated),
            _ => Err(IdentityError::InvalidLength),
        }
    }

    /// Decode a raw MSD record that includes the two-byte company ID.
    pub fn decode_record(record: &[u8]) -> Result<Self, IdentityError> {
        let mut reader = WireReader::new(record);
        let company_id = reader.u16_le()?;
        Self::decode(company_id, reader.remaining())
    }

    /// Decode the hex MSD value in a LAN mDNS TXT record.
    #[allow(clippy::chunks_exact_to_as_chunks)]
    pub fn decode_lan_hex(hex: &[u8]) -> Result<Self, IdentityError> {
        if hex.len() != V1_MSD_LEN * 2 {
            return Err(IdentityError::InvalidLength);
        }
        let mut bytes = [0; V1_MSD_LEN];
        for (byte, digits) in bytes.iter_mut().zip(hex.chunks_exact(2)) {
            *byte = hex_digit(digits[0])? << 4 | hex_digit(digits[1])?;
        }
        Self::decode(MANUFACTURER_ID, &bytes)
    }

    pub fn decode_read_msd(frame: &[u8]) -> Result<Self, IdentityError> {
        let record = ack_body(wire::CMD_READ_MSD as u16, frame)?;
        match record.len().cmp(&(V1_MSD_LEN + 2)) {
            core::cmp::Ordering::Less => Err(IdentityError::Truncated),
            core::cmp::Ordering::Greater => Err(IdentityError::InvalidLength),
            core::cmp::Ordering::Equal => Self::decode_record(record),
        }
    }
}

/// Decode an attached SHT40/AHT20 sample using the slot in its `SensorData`
/// record. Unsupported sensor types and unavailable samples return `None`.
pub fn decode_sensor_reading(
    sensor: &SensorDataRef<'_>,
    msd: &ManufacturerData,
) -> Option<SensorReading> {
    let sensor_type = wire::SensorType::from_wire(u32::from(sensor.sensor_type()))?;
    if !matches!(
        sensor_type,
        wire::SensorType::Sht40 | wire::SensorType::Aht20
    ) {
        return None;
    }
    let MsdFormat::V1 { dynamic_data, .. } = msd.format else {
        return None;
    };

    let configured_start = sensor.msd_data_start_byte();
    let start = if configured_start == 0 || configured_start == u8::MAX {
        usize::from(SHT40_DEFAULT_MSD_START)
    } else {
        usize::from(configured_start)
    };
    let end = start.checked_add(SHT40_MSD_LEN)?;
    let bytes = dynamic_data.get(start..end)?;
    let packed = u32::from(bytes[0]) | (u32::from(bytes[1]) << 8) | (u32::from(bytes[2]) << 16);
    if packed == 0 || packed == 0x00ff_ffff {
        return None;
    }

    let humidity_deci_percent = (packed & SHT40_HUMIDITY_MASK) as u16;
    let temperature_units = ((packed >> SHT40_TEMPERATURE_SHIFT) & SHT40_TEMPERATURE_MASK) as u16;
    if humidity_deci_percent > SHT40_MAX_HUMIDITY_DECI_PERCENT
        || temperature_units > SHT40_MAX_TEMPERATURE_UNITS
    {
        return None;
    }
    Some(SensorReading {
        instance_number: sensor.instance_number(),
        sensor_type,
        temperature_deci_c: temperature_units as i16 - SHT40_TEMPERATURE_BIAS_DECI_C,
        humidity_deci_percent,
    })
}

fn hex_digit(byte: u8) -> Result<u8, IdentityError> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(IdentityError::InvalidMsdHex),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FirmwareVersion<'a> {
    pub major: u8,
    pub minor: u8,
    pub patch: u8,
    /// ASCII build identifier, empty if none was supplied.
    pub commit: &'a str,
}

impl<'a> FirmwareVersion<'a> {
    pub fn decode(frame: &'a [u8]) -> Result<Self, IdentityError> {
        let mut reader = WireReader::new(ack_body(wire::CMD_FIRMWARE_VERSION as u16, frame)?);
        let major = reader.u8()?;
        let minor = reader.u8()?;
        let commit_len = usize::from(reader.u8()?);
        if commit_len > MAX_COMMIT_LEN {
            return Err(IdentityError::InvalidCommit);
        }
        let commit = reader.take(commit_len)?;
        if !commit
            .iter()
            .all(|byte| byte.is_ascii_graphic() || *byte == b' ')
        {
            return Err(IdentityError::InvalidCommit);
        }
        let commit = core::str::from_utf8(commit).map_err(|_| IdentityError::InvalidCommit)?;
        let patch = match reader.remaining() {
            [] => 0,
            [patch] => *patch,
            _ => return Err(IdentityError::InvalidLength),
        };
        Ok(Self {
            major,
            minor,
            patch,
            commit,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FirmwareTarget {
    Esp32,
    Nrf54,
    Efr32Bg22,
    Nrf52811,
    Nrf52840,
    Telink,
    ThirdParty,
    Unknown(u8),
}

impl FirmwareTarget {
    pub const fn to_wire(self) -> u8 {
        match self {
            Self::Esp32 => wire::OD_IDENT_TARGET_ESP32 as u8,
            Self::Nrf54 => wire::OD_IDENT_TARGET_NRF54 as u8,
            Self::Efr32Bg22 => wire::OD_IDENT_TARGET_SILABS as u8,
            Self::Nrf52811 => wire::OD_IDENT_TARGET_NRF52811 as u8,
            Self::Nrf52840 => wire::OD_IDENT_TARGET_NRF52840 as u8,
            Self::Telink => wire::OD_IDENT_TARGET_TELINK as u8,
            Self::ThirdParty => wire::OD_IDENT_TARGET_THIRD_PARTY as u8,
            Self::Unknown(value) => value,
        }
    }
}

impl From<u8> for FirmwareTarget {
    fn from(value: u8) -> Self {
        match u32::from(value) {
            wire::OD_IDENT_TARGET_ESP32 => Self::Esp32,
            wire::OD_IDENT_TARGET_NRF54 => Self::Nrf54,
            wire::OD_IDENT_TARGET_SILABS => Self::Efr32Bg22,
            wire::OD_IDENT_TARGET_NRF52811 => Self::Nrf52811,
            wire::OD_IDENT_TARGET_NRF52840 => Self::Nrf52840,
            wire::OD_IDENT_TARGET_TELINK => Self::Telink,
            wire::OD_IDENT_TARGET_THIRD_PARTY => Self::ThirdParty,
            _ => Self::Unknown(value),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DisplayIdentity {
    pub panel_ic_type: u16,
    pub pixel_width: u16,
    pub pixel_height: u16,
    pub color_scheme: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IdentityTail<'a> {
    pub flags: u8,
    pub max_config: u16,
    pub max_seq_steps: u16,
    pub escapes: u8,
    pub board: Option<&'a str>,
    pub extra: &'a [u8],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceIdentity<'a> {
    pub protocol_minor: u8,
    pub target: FirmwareTarget,
    pub tail: Option<IdentityTail<'a>>,
    displays: [DisplayIdentity; MAX_DISPLAYS],
    count: usize,
}

impl<'a> DeviceIdentity<'a> {
    pub fn new(
        protocol_minor: u8,
        target: FirmwareTarget,
        displays_in: &[DisplayIdentity],
        tail: Option<IdentityTail<'a>>,
    ) -> Result<Self, IdentityError> {
        if displays_in.len() > MAX_DISPLAYS {
            return Err(IdentityError::TooManyDisplays);
        }
        let mut displays = [DisplayIdentity::default(); MAX_DISPLAYS];
        displays[..displays_in.len()].copy_from_slice(displays_in);
        Ok(Self {
            protocol_minor,
            target,
            tail,
            displays,
            count: displays_in.len(),
        })
    }

    pub fn primary_panel(&self) -> Option<(u16, u16)> {
        self.displays()
            .first()
            .map(|d| (d.pixel_width, d.pixel_height))
    }

    pub fn decode(frame: &'a [u8]) -> Result<Self, IdentityError> {
        let mut reader = WireReader::new(ack_body(wire::CMD_READ_IDENT as u16, frame)?);
        let protocol_minor = reader.u8()?;
        let target = FirmwareTarget::from(reader.u8()?);
        let count = usize::from(reader.u8()?);
        let mut displays = [DisplayIdentity::default(); MAX_DISPLAYS];
        let active_displays = displays
            .get_mut(..count)
            .ok_or(IdentityError::TooManyDisplays)?;
        for display in active_displays {
            *display = DisplayIdentity {
                panel_ic_type: reader.u16_le()?,
                pixel_width: reader.u16_le()?,
                pixel_height: reader.u16_le()?,
                color_scheme: reader.u8()?,
            };
        }
        let tail = if reader.remaining().is_empty() {
            None
        } else {
            let flags = reader.u8()?;
            let max_config = reader.u16_le()?;
            let max_seq_steps = reader.u16_le()?;
            let escapes = reader.u8()?;
            let board = decode_board(&mut reader, target)?;
            Some(IdentityTail {
                flags,
                max_config,
                max_seq_steps,
                escapes,
                board,
                extra: reader.remaining(),
            })
        };
        Ok(Self {
            protocol_minor,
            target,
            tail,
            displays,
            count,
        })
    }

    pub fn displays(&self) -> &[DisplayIdentity] {
        &self.displays[..self.count]
    }
}

fn decode_board<'a>(
    reader: &mut WireReader<'a>,
    target: FirmwareTarget,
) -> Result<Option<&'a str>, IdentityError> {
    if reader.remaining().is_empty() {
        return Ok(None);
    }
    let length = usize::from(reader.u8()?);
    if length == 0 {
        return Ok(None);
    }
    if length > wire::OD_IDENT_BOARD_MAX as usize || target == FirmwareTarget::ThirdParty {
        return Err(IdentityError::InvalidBoardName);
    }
    let name = reader.take(length)?;
    if !name.iter().all(|byte| {
        byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(*byte, b'_' | b'-')
    }) {
        return Err(IdentityError::InvalidBoardName);
    }
    core::str::from_utf8(name)
        .map(Some)
        .map_err(|_| IdentityError::InvalidBoardName)
}

fn ack_body(opcode: u16, frame: &[u8]) -> Result<&[u8], IdentityError> {
    match ResponseDecoder::decode(wire::CommandOpcode(opcode), SessionPhase::Reply, frame)
        .map_err(IdentityError::Response)?
    {
        Response::Ack { data, .. } => Ok(data),
        _ => Err(IdentityError::Refused),
    }
}
