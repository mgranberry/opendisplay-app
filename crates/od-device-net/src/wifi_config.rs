//! Allocation-free FlexTLV `WifiConfig` (`0x26`) STA credential extractor (`OD-158`).

use od_proto::config::{decode_config, FlexFraming, TlvView};
use od_proto::generated::tlv_schema::WifiConfigRef;

/// Fixed-size Wi-Fi STA credentials extracted from a validated FlexTLV `WifiConfig` (`0x26`) packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WifiCredentials {
    ssid: [u8; 32],
    ssid_len: u8,
    password: [u8; 32],
    password_len: u8,
    pub encryption_type: u8,
}

impl WifiCredentials {
    pub fn ssid(&self) -> &str {
        core::str::from_utf8(&self.ssid[..usize::from(self.ssid_len)]).unwrap_or("")
    }

    pub fn password(&self) -> &str {
        core::str::from_utf8(&self.password[..usize::from(self.password_len)]).unwrap_or("")
    }
}

fn copy_cstr(src: &[u8; 32]) -> ([u8; 32], u8) {
    let end = src.iter().position(|&b| b == 0).unwrap_or(src.len());
    let mut out = [0u8; 32];
    if core::str::from_utf8(&src[..end]).is_ok() {
        out[..end].copy_from_slice(&src[..end]);
        (out, end as u8)
    } else {
        (out, 0)
    }
}

/// Extracts non-empty Wi-Fi STA credentials from the standard OpenDisplay
/// `WifiConfig` (`0x26`) FlexTLV packet in `flex_blob`.
pub fn extract_wifi_config(flex_blob: &[u8]) -> Option<WifiCredentials> {
    let packets = decode_config(flex_blob).ok()?;
    let wifi = TlvView::<FlexFraming>::new(packets)
        .get::<WifiConfigRef<'_>>()
        .ok()??;
    let (ssid, ssid_len) = copy_cstr(wifi.ssid());
    if ssid_len == 0 {
        return None;
    }
    let (password, password_len) = copy_cstr(wifi.password());
    Some(WifiCredentials {
        ssid,
        ssid_len,
        password,
        password_len,
        encryption_type: wifi.encryption_type(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use od_proto::config::FlexBuilder;
    use od_proto::generated::tlv_schema::WifiConfig;

    #[test]
    fn extract_wifi_config_roundtrips_ssid_and_password() {
        let mut wifi = WifiConfig::zeroed();
        wifi.set_ssid(&{
            let mut s = [0u8; 32];
            s[..6].copy_from_slice(b"mywifi");
            s
        });
        wifi.set_password(&{
            let mut p = [0u8; 32];
            p[..8].copy_from_slice(b"secret42");
            p
        });
        wifi.set_encryption_type(3);

        let mut blob = [0u8; 264];
        let mut b = FlexBuilder::new(&mut blob).unwrap();
        b.push(&wifi).unwrap();
        let encoded = b.finish().unwrap();

        let creds = extract_wifi_config(encoded).expect("wifi config");
        assert_eq!(creds.ssid(), "mywifi");
        assert_eq!(creds.password(), "secret42");
        assert_eq!(creds.encryption_type, 3);
    }

    #[test]
    fn extract_wifi_config_ignores_empty_ssid() {
        let wifi = WifiConfig::zeroed();
        let mut blob = [0u8; 264];
        let mut b = FlexBuilder::new(&mut blob).unwrap();
        b.push(&wifi).unwrap();
        let encoded = b.finish().unwrap();
        assert!(extract_wifi_config(encoded).is_none());
    }
}
