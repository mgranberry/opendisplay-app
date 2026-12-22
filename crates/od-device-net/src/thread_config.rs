//! Private-use variable-length Flex TLV (`0xF0`) for Thread Active Operational
//! Dataset persistence and radio transport mode selection (`OD-137`).
//!
//! Layout (`HEADER_LEN = 6` + `dataset_len` bytes, max dataset = `254` bytes
//! per Thread 1.3 spec `kMaxSize`):
//! - `[0]`     `flags: u8` (`ThreadTransportFlags` bitmask)
//! - `[1..3]`  `idle_poll_ms: u16` LE (SED slow parent poll period)
//! - `[3..5]`  `active_poll_ms: u16` LE (SED active/grace poll period)
//! - `[5]`     `dataset_len: u8` (`0..=254`)
//! - `[6..6+dataset_len]` raw Thread Active Operational Dataset TLVs

use od_proto::config::{
    decode_config, encode_config, ConfigError, FlexFraming, PacketReader, TlvDecode, TlvEncode,
    TlvFraming, LENGTH_PREFIXED_PACKET_ID,
};
use od_proto::wire::{WireReader, WireWriter};

/// Private-use variable-length Flex TLV packet ID (`0xF0`, in the `0xF0..=0xFE`
/// vendor/private range so it cannot collide with upstream OpenDisplay TLV
/// allocations) for Thread dataset & radio mode configuration (`OD-137`).
pub const THREAD_DATASET_TLV_ID: u8 = 0xF0;

/// Maximum Thread Active Operational Dataset TLV length per Thread 1.3 spec.
pub const MAX_THREAD_DATASET_LEN: usize = 254;
pub const THREAD_DATASET_HEADER_LEN: usize = 6;

/// Result of persisting OpenThread runtime settings (`SrpEcdsaKey`,
/// `KeySlaacIidSecretKey`, or an explicit empty state after deletion) (`T9`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OtSettingsSaveResult {
    Saved,
    Unsupported,
    Failed,
}

/// Transport enablement & radio mode flags stored in [`ThreadDatasetTlv`].
///
/// Enforcement contract (`T8`):
/// - `ENABLE_THREAD`: required to start the OpenThread stack (both concurrent
///   and Thread-only modes).
/// - `ENABLE_UDP_TELEMETRY`: gates binding the UDPv6 socket and registering
///   `_opendisplay._udp` in SRP.
/// - `ENABLE_BLE_WHILE_JOINED`: advisory in concurrent firmware builds where
///   BLE remains enabled for local recovery/OTA safety; Thread-only builds
///   never run BLE.
/// - `PREFER_UDP_BULK`: host-side transport preference hint.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ThreadTransportFlags(pub u8);

impl ThreadTransportFlags {
    pub const ENABLE_THREAD: u8 = 1 << 0;
    pub const ENABLE_BLE_WHILE_JOINED: u8 = 1 << 1;
    pub const ENABLE_UDP_TELEMETRY: u8 = 1 << 2;
    pub const PREFER_UDP_BULK: u8 = 1 << 3;

    pub const fn thread_enabled(self) -> bool {
        (self.0 & Self::ENABLE_THREAD) != 0
    }

    pub const fn ble_while_joined(self) -> bool {
        (self.0 & Self::ENABLE_BLE_WHILE_JOINED) != 0
    }

    pub const fn udp_telemetry(self) -> bool {
        (self.0 & Self::ENABLE_UDP_TELEMETRY) != 0
    }

    pub const fn prefer_udp_bulk(self) -> bool {
        (self.0 & Self::PREFER_UDP_BULK) != 0
    }
}

/// Zero-copy borrowed Flex TLV view for Thread operational dataset & SED config.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThreadDatasetTlv<'a> {
    pub flags: ThreadTransportFlags,
    pub idle_poll_ms: u16,
    pub active_poll_ms: u16,
    pub dataset: &'a [u8],
}

impl<'a> ThreadDatasetTlv<'a> {
    pub const ID: u8 = THREAD_DATASET_TLV_ID;

    pub const fn encoded_len(&self) -> usize {
        THREAD_DATASET_HEADER_LEN + self.dataset.len()
    }
}

impl<'a> TlvDecode<'a, u8> for ThreadDatasetTlv<'a> {
    const ID: u8 = THREAD_DATASET_TLV_ID;

    fn decode_tlv(body: &'a [u8]) -> Result<Self, ConfigError> {
        let mut r = WireReader::new(body);
        let flags = ThreadTransportFlags(r.u8().map_err(|_| ConfigError::Truncated)?);
        let idle_poll_ms = r.u16_le().map_err(|_| ConfigError::Truncated)?;
        let active_poll_ms = r.u16_le().map_err(|_| ConfigError::Truncated)?;
        let dataset_len = usize::from(r.u8().map_err(|_| ConfigError::Truncated)?);
        if dataset_len > MAX_THREAD_DATASET_LEN {
            return Err(ConfigError::InvalidBody);
        }
        let dataset = r.take(dataset_len).map_err(|_| ConfigError::Truncated)?;
        if !r.remaining().is_empty() {
            return Err(ConfigError::InvalidBody);
        }
        Ok(Self {
            flags,
            idle_poll_ms,
            active_poll_ms,
            dataset,
        })
    }
}

impl TlvEncode<u8> for ThreadDatasetTlv<'_> {
    const ID: u8 = THREAD_DATASET_TLV_ID;

    fn encoded_len(&self) -> usize {
        THREAD_DATASET_HEADER_LEN + self.dataset.len()
    }

    fn encode_tlv(&self, out: &mut [u8]) -> Result<usize, ConfigError> {
        if self.dataset.len() > MAX_THREAD_DATASET_LEN {
            return Err(ConfigError::InvalidBody);
        }
        let total = THREAD_DATASET_HEADER_LEN
            .checked_add(self.dataset.len())
            .ok_or(ConfigError::InvalidBody)?;
        if out.len() < total {
            return Err(ConfigError::BufferTooShort);
        }
        let mut w = WireWriter::new(out);
        w.u8(self.flags.0)
            .map_err(|_| ConfigError::BufferTooShort)?;
        w.u16_le(self.idle_poll_ms)
            .map_err(|_| ConfigError::BufferTooShort)?;
        w.u16_le(self.active_poll_ms)
            .map_err(|_| ConfigError::BufferTooShort)?;
        w.u8(self.dataset.len() as u8)
            .map_err(|_| ConfigError::BufferTooShort)?;
        w.write(self.dataset)
            .map_err(|_| ConfigError::BufferTooShort)?;
        Ok(w.written().len())
    }
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Decodes an ASCII hex-encoded Thread Active Operational Dataset (ignoring
/// surrounding ASCII whitespace) into `out` without heap allocation.
///
/// Rejects empty strings, odd hex digit counts, non-hex characters, or datasets
/// exceeding [`MAX_THREAD_DATASET_LEN`] (`254` bytes).
pub fn parse_thread_dataset_hex(hex: &[u8], out: &mut [u8]) -> Result<usize, ConfigError> {
    let mut start = 0usize;
    let mut end = hex.len();
    while start < end && hex[start].is_ascii_whitespace() {
        start += 1;
    }
    while end > start && hex[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    let trimmed = &hex[start..end];
    if trimmed.is_empty() || (trimmed.len() & 1) != 0 {
        return Err(ConfigError::InvalidBody);
    }
    let byte_len = trimmed.len() / 2;
    if byte_len > MAX_THREAD_DATASET_LEN {
        return Err(ConfigError::InvalidBody);
    }
    if out.len() < byte_len {
        return Err(ConfigError::BufferTooShort);
    }
    for i in 0..byte_len {
        let hi = hex_nibble(trimmed[i * 2]).ok_or(ConfigError::InvalidBody)?;
        let lo = hex_nibble(trimmed[i * 2 + 1]).ok_or(ConfigError::InvalidBody)?;
        out[i] = (hi << 4) | lo;
    }
    Ok(byte_len)
}

/// Rebuilds a validated FlexTLV configuration blob with `tlv` (`0xF0`) inserted
/// or replaced in place while preserving every other packet verbatim and
/// recomputing the outer Flex length + CRC.
///
/// Uses caller-provided `packets_scratch` (e.g. `[0u8; 4096]`) and `out`
/// (e.g. `[0u8; 4096]`) so it works identically on `no_std` embedded boards
/// (USB-serial bring-up provisioning) and host tools (`provision_thread`).
pub fn upsert_thread_dataset_in_flex_config(
    existing_config: &[u8],
    tlv: &ThreadDatasetTlv<'_>,
    packets_scratch: &mut [u8],
    out: &mut [u8],
) -> Result<usize, ConfigError> {
    let existing_packets = decode_config(existing_config)?;
    let mut reader = PacketReader::new(existing_packets);
    let mut pos = 0usize;
    let mut seq = 0u8;

    while let Some(pkt) = reader.next_packet()? {
        if pkt.id == THREAD_DATASET_TLV_ID {
            continue;
        }
        let header_len: usize = if pkt.id >= LENGTH_PREFIXED_PACKET_ID {
            4
        } else {
            2
        };
        let total = header_len
            .checked_add(pkt.body.len())
            .ok_or(ConfigError::BufferTooShort)?;
        if pos
            .checked_add(total)
            .is_none_or(|end| end > packets_scratch.len())
        {
            return Err(ConfigError::BufferTooShort);
        }
        packets_scratch[pos] = seq;
        packets_scratch[pos + 1] = pkt.id;
        pos += 2;
        if pkt.id >= LENGTH_PREFIXED_PACKET_ID {
            let body_len = u16::try_from(pkt.body.len()).map_err(|_| ConfigError::InvalidBody)?;
            packets_scratch[pos..pos + 2].copy_from_slice(&body_len.to_le_bytes());
            pos += 2;
        }
        packets_scratch[pos..pos + pkt.body.len()].copy_from_slice(pkt.body);
        pos += pkt.body.len();
        seq = seq.checked_add(1).ok_or(ConfigError::InvalidBody)?;
    }

    let written_tlv = FlexFraming::write_record(&mut packets_scratch[pos..], seq, tlv)?;
    pos = pos
        .checked_add(written_tlv)
        .ok_or(ConfigError::BufferTooShort)?;
    encode_config(&packets_scratch[..pos], out)
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    fn check_roundtrip<const N: usize>() {
        let mut ds = [0u8; N];
        let mut i = 0;
        while i < N {
            ds[i] = kani::any();
            i += 1;
        }
        let tlv = ThreadDatasetTlv {
            flags: ThreadTransportFlags(kani::any()),
            idle_poll_ms: kani::any(),
            active_poll_ms: kani::any(),
            dataset: &ds,
        };
        let mut buf = [0u8; 32];
        let total = THREAD_DATASET_HEADER_LEN + N;
        let written = tlv.encode_tlv(&mut buf[..total]).unwrap();
        assert!(written == total);

        let decoded = ThreadDatasetTlv::decode_tlv(&buf[..total]).unwrap();
        assert!(decoded.flags.0 == tlv.flags.0);
        assert!(decoded.idle_poll_ms == tlv.idle_poll_ms);
        assert!(decoded.active_poll_ms == tlv.active_poll_ms);
        assert!(decoded.dataset.len() == N);
        if N > 0 {
            let witness: usize = kani::any();
            kani::assume(witness < N);
            assert!(decoded.dataset[witness] == ds[witness]);
        }

        // One-byte-short buffer is rejected without panicking.
        assert!(tlv.encode_tlv(&mut buf[..total - 1]) == Err(ConfigError::BufferTooShort));
        // Trailing garbage byte is rejected.
        assert!(ThreadDatasetTlv::decode_tlv(&buf[..total + 1]) == Err(ConfigError::InvalidBody));
    }

    #[kani::proof]
    fn proof_thread_dataset_tlv_roundtrip() {
        check_roundtrip::<0>();
        check_roundtrip::<1>();
        check_roundtrip::<16>();

        // Oversized dataset_len (255 > MAX_THREAD_DATASET_LEN) is rejected.
        let bad_header = [0u8, 0, 0, 0, 0, 255];
        assert!(ThreadDatasetTlv::decode_tlv(&bad_header) == Err(ConfigError::InvalidBody));
        kani::cover!(true);
    }
}
