//! Persistent ODBN format shared by the Nordic and ESP32 flash adapters.
//! Keep the original config CRC convention (zero the first two magic bytes)
//! for records already on flash. The magic is also checked independently.
use od_proto::config::config_crc;

pub const BOND_RECORD_LEN: usize = 48;
const BOND_MAGIC: [u8; 4] = *b"ODBN";

pub fn encode_bond_record(bond: &crate::BondInformation) -> [u8; BOND_RECORD_LEN] {
    let mut buf = [0u8; BOND_RECORD_LEN];
    buf[..4].copy_from_slice(&BOND_MAGIC);
    buf[4..20].copy_from_slice(&bond.ltk.0.to_le_bytes());
    buf[20] = bond.identity.addr.kind.as_raw();
    buf[21..27].copy_from_slice(bond.identity.addr.addr.raw());
    if let Some(irk) = bond.identity.irk {
        buf[27] = 1;
        buf[28..44].copy_from_slice(&irk.0.get().to_le_bytes());
    }
    buf[44] = match bond.security_level {
        crate::SecurityLevel::NoEncryption => 0,
        crate::SecurityLevel::Encrypted => 1,
        crate::SecurityLevel::EncryptedAuthenticated => 2,
    };
    buf[45] = u8::from(bond.is_bonded);
    let crc = config_crc(&buf[..46]).expect("fixed record includes CRC prefix");
    buf[46..48].copy_from_slice(&crc.to_le_bytes());
    buf
}

pub fn decode_bond_record(buf: &[u8; BOND_RECORD_LEN]) -> Option<crate::BondInformation> {
    if buf[..4] != BOND_MAGIC {
        return None;
    }
    let expected = u16::from_le_bytes([buf[46], buf[47]]);
    if config_crc(&buf[..46]).ok()? != expected {
        return None;
    }
    let ltk = crate::LongTermKey(u128::from_le_bytes(buf[4..20].try_into().ok()?));
    let kind = crate::AddrKind::new(buf[20]);
    let mut raw = [0u8; 6];
    raw.copy_from_slice(&buf[21..27]);
    let irk = if buf[27] == 1 {
        let val = core::num::NonZeroU128::new(u128::from_le_bytes(buf[28..44].try_into().ok()?))?;
        Some(crate::IdentityResolvingKey(val))
    } else {
        None
    };
    let security_level = match buf[44] {
        1 => crate::SecurityLevel::Encrypted,
        2 => crate::SecurityLevel::EncryptedAuthenticated,
        _ => crate::SecurityLevel::NoEncryption,
    };
    let is_bonded = buf[45] != 0;
    Some(crate::BondInformation::new(
        crate::Identity {
            addr: crate::Address::new(kind, crate::BdAddr::new(raw)),
            irk,
        },
        ltk,
        security_level,
        is_bonded,
    ))
}

/// Load and decode a persisted `ODBN` bond record from an async single-sector backend.
pub async fn load_bond_record<S: crate::AsyncBondSector>(
    sector: &mut S,
) -> Option<crate::BondInformation> {
    let mut buf = [0u8; BOND_RECORD_LEN];
    sector.read_bond(&mut buf).await.ok()?;
    decode_bond_record(&buf)
}

/// Encode and write an `ODBN` bond record to an async single-sector backend.
///
/// Checks `allow_write` before starting and passes it into
/// [`crate::AsyncBondSector::write_bond`] so power drops during an async flash
/// lock wait return [`crate::ConfigCommitError::Busy`] before erasing flash.
pub async fn save_bond_record<S: crate::AsyncBondSector>(
    sector: &mut S,
    bond: &crate::BondInformation,
    allow_write: impl Fn() -> bool,
) -> Result<(), crate::ConfigCommitError> {
    if !allow_write() {
        return Err(crate::ConfigCommitError::Busy);
    }
    let record = encode_bond_record(bond);
    sector.write_bond(&record, allow_write).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AddrKind, Address, BdAddr, BondInformation, Identity, IdentityResolvingKey, LongTermKey,
        SecurityLevel,
    };
    use core::num::NonZeroU128;

    #[test]
    fn persisted_bonds_round_trip_and_reject_corruption() {
        for irk in [None, NonZeroU128::new(123).map(IdentityResolvingKey)] {
            let bond = BondInformation::new(
                Identity {
                    addr: Address::new(AddrKind::new(1), BdAddr::new([1, 2, 3, 4, 5, 6])),
                    irk,
                },
                LongTermKey(42),
                SecurityLevel::EncryptedAuthenticated,
                true,
            );
            let record = encode_bond_record(&bond);
            assert_eq!(&record[..4], b"ODBN");
            assert_eq!(&record[20..27], &[1, 1, 2, 3, 4, 5, 6]);
            assert_eq!(record[27], u8::from(irk.is_some()));
            assert_eq!(&record[44..46], &[2, 1]);
            let loaded = decode_bond_record(&record).unwrap();
            assert_eq!(encode_bond_record(&loaded), record);
            for index in 0..record.len() {
                let mut damaged = record;
                damaged[index] ^= 1;
                assert!(decode_bond_record(&damaged).is_none());
            }
        }
    }
}
