//! Zero-alloc BLE Advertisement Data (AD-structure) parser for OpenDisplay tags.

use crate::OPENDISPLAY_BLE_SERVICE_UUID_16;
use od_proto::identity::ManufacturerData;

/// Maximum UTF-8 bytes retained for a discovered tag's local name.
pub const MAX_TAG_NAME_LEN: usize = 32;

const AD_TYPE_INCOMPLETE_UUID16_LIST: u8 = 0x02;
const AD_TYPE_COMPLETE_UUID16_LIST: u8 = 0x03;
const AD_TYPE_SHORTENED_LOCAL_NAME: u8 = 0x08;
const AD_TYPE_COMPLETE_LOCAL_NAME: u8 = 0x09;
const AD_TYPE_MANUFACTURER_DATA: u8 = 0xFF;

/// Decoded OpenDisplay tag advertisement metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredTag {
    pub has_opendisplay_service: bool,
    pub name: heapless::String<MAX_TAG_NAME_LEN>,
    pub msd: Option<ManufacturerData>,
}

/// Parse raw BLE advertising / scan-response AD structures into a [`DiscoveredTag`].
///
/// Returns `Some(tag)` if the payload advertises the `0x2446` OpenDisplay 16-bit
/// service UUID or contains a valid OpenDisplay Manufacturer Specific Data record.
/// Malformed or truncated AD structures stop parsing cleanly without panicking.
pub fn parse_opendisplay_advertisement(adv_data: &[u8]) -> Option<DiscoveredTag> {
    let mut has_opendisplay_service = false;
    let mut name: heapless::String<MAX_TAG_NAME_LEN> = heapless::String::new();
    let mut msd: Option<ManufacturerData> = None;

    let mut pos = 0usize;
    while pos < adv_data.len() {
        let len = adv_data[pos] as usize;
        if len == 0 {
            break;
        }
        let end = pos.checked_add(1)?.checked_add(len)?;
        if end > adv_data.len() {
            break;
        }
        let ad_type = adv_data[pos + 1];
        let payload = &adv_data[pos + 2..end];
        pos = end;

        match ad_type {
            AD_TYPE_INCOMPLETE_UUID16_LIST | AD_TYPE_COMPLETE_UUID16_LIST => {
                let mut i = 0usize;
                while i + 2 <= payload.len() {
                    let uuid = u16::from_le_bytes([payload[i], payload[i + 1]]);
                    if uuid == OPENDISPLAY_BLE_SERVICE_UUID_16 {
                        has_opendisplay_service = true;
                        break;
                    }
                    i += 2;
                }
            }
            AD_TYPE_SHORTENED_LOCAL_NAME | AD_TYPE_COMPLETE_LOCAL_NAME => {
                if let Ok(s) = core::str::from_utf8(payload) {
                    name.clear();
                    for ch in s.chars() {
                        if name.push(ch).is_err() {
                            break;
                        }
                    }
                }
            }
            AD_TYPE_MANUFACTURER_DATA if payload.len() >= 2 => {
                let company_id = u16::from_le_bytes([payload[0], payload[1]]);
                if let Ok(decoded) = ManufacturerData::decode(company_id, &payload[2..]) {
                    msd = Some(decoded);
                }
            }
            _ => {}
        }
    }

    if has_opendisplay_service || msd.is_some() {
        Some(DiscoveredTag {
            has_opendisplay_service,
            name,
            msd,
        })
    } else {
        None
    }
}
