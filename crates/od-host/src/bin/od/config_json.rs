//! OpenDisplay web-toolbox JSON (`oep_config.json`) import and export for a Flex config blob.
//!
//! Shape: `{"version":1,"minor_version":N,"packets":[{"id":"4","name":"power_option",
//! "fields":{"tx_power":"0x8",...}}],...}`. Fixed-size packets are written field by field from the
//! generated `CONFIG_FIELDS` table. The web tool drops length-prefixed packets (display modes, LUTs,
//! calibration) on export, so those, and any packet without a field table, are carried as
//! `"raw":"<hex body>"` instead. Export is lossless for every config the device would accept;
//! import builds the same packets back in the same order. Packet numbers are not semantic and are
//! renumbered 0, 1, 2, ... (as the web tool does); legacy packets are kept ahead of length-prefixed
//! ones, which the wire format requires.

use serde_json::{json, Map, Value};

use od_proto::config::{encode_config, ConfigWriter, FlexEnvelope, LENGTH_PREFIXED_PACKET_ID};
use od_proto::generated::tlv_schema::{legacy_body_len, ConfigField};

use super::{fields_of, packet_bodies};

/// Untyped fields up to eight bytes wide are little-endian numbers (as in the web tool).
const MAX_NUMERIC_FIELD_WIDTH: usize = 8;
/// Largest outer config the device accepts (`ConfigWriter::MAX_SIZE`), plus slack for assembly.
const ASSEMBLY_CAP: usize = 4096;
const JSON_FORMAT_VERSION: u64 = 1;

fn packet_name(id: u8) -> Option<&'static str> {
    fields_of(id).next().map(|f| f.packet)
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

fn parse_hex(text: &str) -> Result<Vec<u8>, String> {
    let trimmed = text.trim();
    let digits = trimmed.strip_prefix("0x").unwrap_or(trimmed);
    let nibbles = digits
        .chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| {
            c.to_digit(16)
                .and_then(|d| u8::try_from(d).ok())
                .ok_or_else(|| format!("invalid hex digit '{c}' in '{text}'"))
        })
        .collect::<Result<Vec<u8>, String>>()?;
    if nibbles.len() % 2 != 0 {
        return Err(format!("odd number of hex digits in '{text}'"));
    }
    Ok(nibbles
        .chunks(2)
        .map(|pair| pair[0] << 4 | pair[1])
        .collect())
}

/// The web tool treats `ssid` and `password` as text whatever the schema says.
fn is_text(field: &ConfigField) -> bool {
    field.kind == "text" || field.field == "ssid" || field.field == "password"
}

/// The web tool's rule: text and byte blobs are named by type (`encryption_key` always is a blob);
/// everything else up to eight bytes wide is a little-endian number.
fn is_numeric(field: &ConfigField) -> bool {
    !is_text(field)
        && field.kind != "bytes"
        && field.field != "encryption_key"
        && field.width <= MAX_NUMERIC_FIELD_WIDTH
}

fn export_field(body: &[u8], field: &ConfigField) -> Result<Value, String> {
    let bytes = body
        .get(field.offset..field.offset + field.width)
        .ok_or_else(|| format!("{}.{} lies outside its packet", field.packet, field.field))?;
    if is_numeric(field) {
        let mut le = [0u8; 8];
        le[..field.width].copy_from_slice(bytes);
        return Ok(Value::String(format!("0x{:x}", u64::from_le_bytes(le))));
    }
    if is_text(field) {
        // A clean string is NUL-terminated, then NUL padded, and valid UTF-8.
        let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
        let clean = bytes[end..].iter().all(|b| *b == 0) && end < bytes.len();
        if let (true, Ok(text)) = (clean, std::str::from_utf8(&bytes[..end])) {
            return Ok(Value::String(text.to_string()));
        }
        return Ok(json!({ "hex": hex(bytes) }));
    }
    Ok(Value::String(hex(bytes)))
}

/// Export `raw` (a CRC-valid outer config) as web-toolbox JSON.
pub(super) fn export_json(raw: &[u8]) -> Result<String, String> {
    FlexEnvelope::parse(raw).map_err(|e| format!("invalid config: {e:?}"))?;
    // Only export what the device would accept back, so import(export(x)) can always succeed.
    ConfigWriter::new(raw).map_err(|e| format!("config fails write validation: {e:?}"))?;
    let mut packets = Vec::new();
    for (id, start, len) in packet_bodies(raw)? {
        let body = &raw[start..start + len];
        let name = packet_name(id).unwrap_or("unknown");
        let mut packet = Map::new();
        packet.insert("id".into(), Value::String(id.to_string()));
        packet.insert("name".into(), Value::String(name.into()));
        if id >= LENGTH_PREFIXED_PACKET_ID || packet_name(id).is_none() {
            packet.insert("raw".into(), Value::String(hex(body)));
        } else {
            let mut fields = Map::new();
            for field in fields_of(id) {
                fields.insert(field.field.into(), export_field(body, field)?);
            }
            packet.insert("fields".into(), Value::Object(fields));
        }
        packets.push(Value::Object(packet));
    }
    let doc = json!({
        "version": JSON_FORMAT_VERSION,
        "minor_version": 0,
        "packets": packets,
        "exported_by": "od config",
    });
    serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())
}

fn parse_id(value: &Value) -> Result<u8, String> {
    let text = match value {
        Value::String(s) => s.trim().to_string(),
        Value::Number(n) => n.to_string(),
        other => return Err(format!("bad packet id {other}")),
    };
    let parsed = match text.strip_prefix("0x") {
        Some(hex) => u64::from_str_radix(hex, 16),
        None => text.parse::<u64>(),
    };
    parsed
        .ok()
        .and_then(|id| u8::try_from(id).ok())
        .ok_or_else(|| format!("bad packet id '{text}'"))
}

fn parse_number(value: &Value, what: &str) -> Result<u64, String> {
    let parsed = match value {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => {
            let s = s.trim();
            match s.strip_prefix("0x") {
                Some(hex) => u64::from_str_radix(hex, 16).ok(),
                None => s.parse::<u64>().ok(),
            }
        }
        _ => None,
    };
    parsed.ok_or_else(|| format!("{what}: expected a number, got {value}"))
}

fn import_field(body: &mut [u8], field: &ConfigField, value: &Value) -> Result<(), String> {
    let what = format!("{}.{}", field.packet, field.field);
    let target = body
        .get_mut(field.offset..field.offset + field.width)
        .ok_or_else(|| format!("{what} lies outside its packet"))?;
    if let Some(obj) = value.as_object() {
        let raw = obj
            .get("hex")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("{what}: object values need a \"hex\" string"))?;
        let bytes = parse_hex(raw)?;
        if bytes.len() != field.width {
            return Err(format!(
                "{what}: expected {} bytes, got {}",
                field.width,
                bytes.len()
            ));
        }
        target.copy_from_slice(&bytes);
        return Ok(());
    }
    if is_numeric(field) {
        let v = parse_number(value, &what)?;
        if field.width < MAX_NUMERIC_FIELD_WIDTH && v >> (8 * field.width) != 0 {
            return Err(format!(
                "{what}: {v} does not fit in {} byte(s)",
                field.width
            ));
        }
        // Bits outside `field.mask` are kept: a newer firmware may define them, and export must
        // always import back. The device validates the config when it is written.
        target.copy_from_slice(&v.to_le_bytes()[..field.width]);
        return Ok(());
    }
    let text = value
        .as_str()
        .ok_or_else(|| format!("{what}: expected a string, got {value}"))?;
    if is_text(field) {
        let bytes = text.as_bytes();
        // Keep the last byte as a NUL terminator.
        if bytes.len() >= field.width {
            return Err(format!(
                "{what}: text longer than {} bytes",
                field.width - 1
            ));
        }
        target.fill(0);
        target[..bytes.len()].copy_from_slice(bytes);
        return Ok(());
    }
    let bytes = parse_hex(text)?;
    if bytes.len() > field.width {
        return Err(format!(
            "{what}: {} bytes exceed the {}-byte field",
            bytes.len(),
            field.width
        ));
    }
    target.fill(0);
    target[..bytes.len()].copy_from_slice(&bytes);
    Ok(())
}

/// Build a CRC-valid outer config from web-toolbox JSON.
pub(super) fn import_json(text: &str) -> Result<Vec<u8>, String> {
    let doc: Value = serde_json::from_str(text).map_err(|e| format!("invalid JSON: {e}"))?;
    let packets = doc
        .get("packets")
        .and_then(Value::as_array)
        .ok_or("JSON has no \"packets\" array")?;
    let mut entries: Vec<(u8, Vec<u8>)> = Vec::new();
    for packet in packets {
        let id = parse_id(packet.get("id").ok_or("packet without \"id\"")?)?;
        let body = match (packet.get("raw"), packet.get("fields")) {
            (Some(_), Some(_)) => return Err(format!("packet {id}: has both raw and fields")),
            (Some(raw), None) => parse_hex(raw.as_str().ok_or("\"raw\" must be a hex string")?)?,
            (None, Some(fields)) => {
                let len = legacy_body_len(id)
                    .filter(|_| packet_name(id).is_some())
                    .ok_or_else(|| format!("packet {id}: unknown packet type (use \"raw\")"))?;
                let fields = fields
                    .as_object()
                    .ok_or_else(|| format!("packet {id}: \"fields\" must be an object"))?;
                let mut body = vec![0u8; len];
                for (name, value) in fields {
                    let spec = fields_of(id)
                        .find(|f| f.field == name)
                        .ok_or_else(|| format!("packet {id}: unknown field '{name}'"))?;
                    import_field(&mut body, spec, value)?;
                }
                body
            }
            (None, None) => return Err(format!("packet {id}: needs \"fields\" or \"raw\"")),
        };
        entries.push((id, body));
    }
    // Keep the document's order, but legacy packets must precede length-prefixed ones.
    entries.sort_by_key(|(id, _)| *id >= LENGTH_PREFIXED_PACKET_ID);
    let mut bytes = Vec::new();
    for (seq, (id, body)) in entries.iter().enumerate() {
        bytes.push(u8::try_from(seq).map_err(|_| "too many packets")?);
        bytes.push(*id);
        if *id >= LENGTH_PREFIXED_PACKET_ID {
            let len = u16::try_from(body.len()).map_err(|_| format!("packet {id} too large"))?;
            bytes.extend_from_slice(&len.to_le_bytes());
        } else if let Some(expected) = legacy_body_len(*id) {
            if body.len() != expected {
                return Err(format!(
                    "packet {id}: body is {} bytes, expected {expected}",
                    body.len()
                ));
            }
        }
        bytes.extend_from_slice(body);
    }
    let mut out = vec![0u8; ASSEMBLY_CAP];
    let len =
        encode_config(&bytes, &mut out).map_err(|e| format!("cannot encode config: {e:?}"))?;
    out.truncate(len);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use od_proto::config::{config_crc, ConfigWriter};
    use od_proto::generated::tlv_schema::{PowerOptionRef, SystemConfigRef, CONFIG_FIELDS};

    /// Real EN04 7.5" config as read over BLE.
    const EN04_CONFIG: &[u8] = include_bytes!("testdata/en04_7in5_config.bin");

    /// Small deterministic xorshift PRNG so failures reproduce from the printed seed.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
        fn byte(&mut self) -> u8 {
            self.next() as u8
        }
        fn bytes(&mut self, n: usize) -> Vec<u8> {
            (0..n).map(|_| self.byte()).collect()
        }
    }

    fn fixed_packet_ids() -> Vec<u8> {
        let mut ids: Vec<u8> = CONFIG_FIELDS.iter().map(|f| f.packet_id).collect();
        ids.dedup();
        ids
    }

    /// Random body for a fixed packet: random bytes, but undefined bits of masked fields cleared.
    fn random_fixed_body(rng: &mut Rng, id: u8) -> Vec<u8> {
        let mut body = rng.bytes(legacy_body_len(id).unwrap());
        for f in fields_of(id) {
            if f.mask != 0xff {
                body[f.offset] &= f.mask;
            }
        }
        body
    }

    /// Build a canonical config (packets in id order, numbered from zero) independently of
    /// `import_json`, using only the shared outer-frame encoder.
    fn build_config(entries: &mut [(u8, Vec<u8>)]) -> Option<Vec<u8>> {
        entries.sort_by_key(|(id, _)| *id);
        let mut packets = Vec::new();
        for (seq, (id, body)) in entries.iter().enumerate() {
            packets.push(seq as u8);
            packets.push(*id);
            if *id >= LENGTH_PREFIXED_PACKET_ID {
                packets.extend_from_slice(&(body.len() as u16).to_le_bytes());
            }
            packets.extend_from_slice(body);
        }
        let mut out = vec![0u8; 4096];
        let len = encode_config(&packets, &mut out).ok()?;
        out.truncate(len);
        Some(out)
    }

    fn pick_allowed_fixed_id(
        rng: &mut Rng,
        ids: &[u8],
        counts: &mut [u8; od_proto::generated::tlv_schema::KNOWN_PACKET_COUNT],
    ) -> Option<u8> {
        use od_proto::generated::tlv_schema::{packet_multiplicity_index, PACKET_MULTIPLICITY};
        let available: Vec<u8> = ids
            .iter()
            .copied()
            .filter(|&id| match packet_multiplicity_index(id) {
                Some(idx) => counts[idx] < PACKET_MULTIPLICITY[idx].max_instances,
                None => true,
            })
            .collect();
        if available.is_empty() {
            return None;
        }
        let id = available[rng.below(available.len())];
        if let Some(idx) = packet_multiplicity_index(id) {
            counts[idx] += 1;
        }
        Some(id)
    }

    fn random_config(rng: &mut Rng) -> Option<Vec<u8>> {
        let ids = fixed_packet_ids();
        let mut counts = [0u8; od_proto::generated::tlv_schema::KNOWN_PACKET_COUNT];
        let mut entries = Vec::new();
        for _ in 0..1 + rng.below(8) {
            if rng.below(4) == 0 {
                // Unknown extended packet: opaque, any body.
                let id = 0xb3 + rng.byte() % 0x4c;
                let len = rng.below(48);
                entries.push((id, rng.bytes(len)));
            } else if let Some(id) = pick_allowed_fixed_id(rng, &ids, &mut counts) {
                entries.push((id, random_fixed_body(rng, id)));
            }
        }
        build_config(&mut entries)
    }

    /// The same packets in the same order, renumbered 0, 1, 2, ... with the outer length filled in.
    fn canonical(raw: &[u8]) -> Vec<u8> {
        let mut packets = Vec::new();
        for (seq, (id, start, len)) in packet_bodies(raw).unwrap().into_iter().enumerate() {
            packets.push(seq as u8);
            packets.push(id);
            if id >= LENGTH_PREFIXED_PACKET_ID {
                packets.extend_from_slice(&(len as u16).to_le_bytes());
            }
            packets.extend_from_slice(&raw[start..start + len]);
        }
        let mut out = vec![0u8; 4096];
        let n = encode_config(&packets, &mut out).unwrap();
        out.truncate(n);
        out
    }

    #[test]
    fn real_config_round_trips_to_canonical_form() {
        let json = export_json(EN04_CONFIG).unwrap();
        let back = import_json(&json).unwrap();
        assert_eq!(back, canonical(EN04_CONFIG));
        // Same packets, same order, same bodies: only numbering and the length field differ.
        let (a, b) = (
            packet_bodies(EN04_CONFIG).unwrap(),
            packet_bodies(&back).unwrap(),
        );
        assert_eq!(a.len(), b.len());
        for ((ia, sa, la), (ib, sb, lb)) in a.iter().zip(&b) {
            assert_eq!(ia, ib);
            assert_eq!(&EN04_CONFIG[*sa..sa + la], &back[*sb..sb + lb]);
        }
        assert!(json.contains("\"tx_power\": \"0x8\""), "{json}");
    }

    /// bytes -> JSON -> bytes is the identity for every valid config.
    #[test]
    fn fuzz_bytes_json_bytes() {
        let mut rng = Rng(0x0D15_B1A9_C0FF_EE01);
        let (mut checked, mut skipped) = (0, 0);
        for case in 0..4000 {
            let Some(config) = random_config(&mut rng) else {
                skipped += 1;
                continue;
            };
            let json = export_json(&config).unwrap_or_else(|e| panic!("case {case}: export: {e}"));
            let back =
                import_json(&json).unwrap_or_else(|e| panic!("case {case}: import: {e}\n{json}"));
            assert_eq!(back, config, "case {case}\n{json}");
            checked += 1;
        }
        assert!(
            checked > 3500,
            "generator rejected too many cases: {skipped}"
        );
    }

    /// Exported numbers equal what the generated typed accessors read from the same bytes: an
    /// independent oracle for the offset/width table.
    #[test]
    fn fuzz_export_matches_typed_accessors() {
        let mut rng = Rng(0xACCE_5504_5EED_0002);
        for case in 0..2000 {
            let power = random_fixed_body(&mut rng, 0x04);
            let system = random_fixed_body(&mut rng, 0x01);
            let mut entries = vec![(0x04, power.clone()), (0x01, system.clone())];
            let config = build_config(&mut entries).unwrap();
            let doc: Value = serde_json::from_str(&export_json(&config).unwrap()).unwrap();
            let field = |packet_idx: usize, name: &str| -> u32 {
                u32::try_from(
                    parse_number(&doc["packets"][packet_idx]["fields"][name], name).unwrap(),
                )
                .unwrap()
            };
            // Packets are written in id order: system_config (0x01) then power_option (0x04).
            let s = SystemConfigRef::decode_ref(&system).unwrap();
            assert_eq!(field(0, "ic_type"), u32::from(s.ic_type()), "case {case}");
            assert_eq!(
                field(0, "communication_modes"),
                u32::from(s.communication_modes()),
                "case {case}"
            );
            assert_eq!(
                field(0, "device_flags"),
                u32::from(s.device_flags()),
                "case {case}"
            );
            assert_eq!(field(0, "pwr_pin"), u32::from(s.pwr_pin()), "case {case}");
            let p = PowerOptionRef::decode_ref(&power).unwrap();
            assert_eq!(
                field(1, "power_mode"),
                u32::from(p.power_mode()),
                "case {case}"
            );
            assert_eq!(
                field(1, "battery_capacity_mah"),
                p.battery_capacity_mah(),
                "case {case}"
            );
            assert_eq!(
                field(1, "sleep_timeout_ms"),
                u32::from(p.sleep_timeout_ms()),
                "case {case}"
            );
            assert_eq!(field(1, "tx_power"), u32::from(p.tx_power()), "case {case}");
            assert_eq!(
                field(1, "sleep_flags"),
                u32::from(p.sleep_flags()),
                "case {case}"
            );
            assert_eq!(
                field(1, "battery_sense_pin"),
                u32::from(p.battery_sense_pin()),
                "case {case}"
            );
            assert_eq!(
                field(1, "battery_sense_enable_pin"),
                u32::from(p.battery_sense_enable_pin()),
                "case {case}"
            );
            assert_eq!(
                field(1, "battery_sense_flags"),
                u32::from(p.battery_sense_flags()),
                "case {case}"
            );
            assert_eq!(
                field(1, "capacity_estimator"),
                u32::from(p.capacity_estimator()),
                "case {case}"
            );
            assert_eq!(
                field(1, "voltage_scaling_factor"),
                u32::from(p.voltage_scaling_factor()),
                "case {case}"
            );
            assert_eq!(
                field(1, "deep_sleep_current_ua"),
                p.deep_sleep_current_ua(),
                "case {case}"
            );
            assert_eq!(
                field(1, "deep_sleep_time_seconds"),
                u32::from(p.deep_sleep_time_seconds()),
                "case {case}"
            );
            assert_eq!(
                field(1, "charge_enable_pin"),
                u32::from(p.charge_enable_pin()),
                "case {case}"
            );
            assert_eq!(
                field(1, "charge_state_pin"),
                u32::from(p.charge_state_pin()),
                "case {case}"
            );
            assert_eq!(
                field(1, "charger_flags"),
                u32::from(p.charger_flags()),
                "case {case}"
            );
            assert_eq!(
                field(1, "min_wake_time_seconds"),
                u32::from(p.min_wake_time_seconds()),
                "case {case}"
            );
            assert_eq!(
                field(1, "screen_timeout_seconds"),
                u32::from(p.screen_timeout_seconds()),
                "case {case}"
            );
        }
    }

    fn random_number_text(rng: &mut Rng, v: u64) -> Value {
        match rng.below(3) {
            0 => Value::String(format!("0x{v:x}")),
            1 => Value::String(v.to_string()),
            _ => json!(v),
        }
    }

    type Chosen<'a> = Vec<(u8, Vec<(&'a ConfigField, Vec<u8>)>)>;

    /// A random valid JSON document with the values it was built from.
    fn random_doc<'a>(rng: &mut Rng, ids: &[u8]) -> (String, Chosen<'a>) {
        let mut packets = Vec::new();
        let mut chosen: Chosen = Vec::new();
        let mut counts = [0u8; od_proto::generated::tlv_schema::KNOWN_PACKET_COUNT];
        for _ in 0..1 + rng.below(6) {
            let Some(id) = pick_allowed_fixed_id(rng, ids, &mut counts) else {
                break;
            };
            let mut fields = Map::new();
            let mut picked = Vec::new();
            for f in fields_of(id) {
                if rng.below(3) == 0 {
                    continue; // omitted fields must default to zero
                }
                let (value, bytes) = if is_numeric(f) {
                    // Stay below 2^48 so the web tool's float arithmetic is exact.
                    let mut v = rng.next() & ((1u64 << (8 * f.width.min(6))) - 1);
                    if f.width == 1 && f.mask != 0xff {
                        v &= u64::from(f.mask);
                    }
                    (
                        random_number_text(rng, v),
                        v.to_le_bytes()[..f.width].to_vec(),
                    )
                } else if is_text(f) {
                    let len = rng.below(f.width);
                    let text: String = (0..len).map(|_| (b'a' + rng.byte() % 26) as char).collect();
                    let mut bytes = text.clone().into_bytes();
                    bytes.resize(f.width, 0);
                    (Value::String(text), bytes)
                } else {
                    let bytes = rng.bytes(f.width);
                    (Value::String(hex(&bytes)), bytes)
                };
                fields.insert(f.field.to_string(), value);
                picked.push((f, bytes));
            }
            packets.push(json!({"id": id.to_string(), "name": "x", "fields": fields}));
            chosen.push((id, picked));
        }
        let text = json!({"version": 1, "packets": packets}).to_string();
        (text, chosen)
    }

    /// JSON -> bytes -> JSON keeps every chosen value and is idempotent.
    #[test]
    fn fuzz_json_bytes_json() {
        let mut rng = Rng(0x15AB_E11E_D0C5_0003);
        let ids = fixed_packet_ids();
        for case in 0..3000 {
            let (text, chosen) = random_doc(&mut rng, &ids);
            let config = match import_json(&text) {
                Ok(c) => c,
                Err(e) => panic!("case {case}: import failed: {e}\n{text}"),
            };
            FlexEnvelope::parse(&config).unwrap();
            ConfigWriter::new(&config).unwrap();

            // Every chosen field is present in the bytes, in the instance it was assigned to.
            let bodies = packet_bodies(&config).unwrap();
            let mut order: Vec<usize> = (0..chosen.len()).collect();
            order.sort_by_key(|i| chosen[*i].0 >= LENGTH_PREFIXED_PACKET_ID); // importer's order
            for (slot, src) in order.iter().enumerate() {
                let (id, picked) = &chosen[*src];
                let (body_id, start, _) = bodies[slot];
                assert_eq!(body_id, *id, "case {case}");
                for (f, bytes) in picked {
                    assert_eq!(
                        &config[start + f.offset..start + f.offset + f.width],
                        bytes.as_slice(),
                        "case {case}: {}.{}",
                        f.packet,
                        f.field
                    );
                }
            }
            // Idempotence: a second pass changes nothing.
            let once = export_json(&config).unwrap();
            let twice = export_json(&import_json(&once).unwrap()).unwrap();
            assert_eq!(once, twice, "case {case}");
        }
    }

    /// Differential test: the web toolbox's own serializer (run under node, lifted verbatim from
    /// its `index.html`) must produce byte-identical configs to `import_json` for the same JSON.
    /// Skipped when node, PyYAML, or the vendored toolbox is unavailable.
    #[test]
    fn matches_web_toolbox_serializer() {
        use std::io::Write as _;
        use std::process::{Command, Stdio};
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let toolbox = root.join("../../upstream/opendisplay.org/httpdocs/firmware/toolbox");
        let oracle = root.join("tests/support/web_toolbox_oracle.js");
        if !toolbox.join("index.html").exists() {
            eprintln!("skipping: toolbox source not vendored");
            return;
        }
        let mut rng = Rng(0x00DD_BA11_C0DE_0006);
        let ids = fixed_packet_ids();
        let mut docs = Vec::new();
        for _ in 0..400 {
            // Distinct ids in ascending order: the web tool sorts by id (then instance_number).
            let mut chosen_ids: Vec<u8> =
                ids.iter().copied().filter(|_| rng.below(3) == 0).collect();
            if chosen_ids.is_empty() {
                chosen_ids.push(ids[0]);
            }
            let packets: Vec<Value> = chosen_ids
                .iter()
                .map(|id| random_doc(&mut rng, &[*id]).0)
                .map(|text| serde_json::from_str::<Value>(&text).unwrap()["packets"][0].clone())
                .collect();
            docs.push(json!({"version": 1, "packets": packets}).to_string());
        }
        let mut child = match Command::new("node")
            .arg(&oracle)
            .arg(&toolbox)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(e) => {
                eprintln!("skipping: cannot run node: {e}");
                return;
            }
        };
        child
            .stdin
            .take()
            .unwrap()
            .write_all(docs.join("\n").as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            if err.contains("yaml") || err.contains("ENOENT") {
                eprintln!("skipping: oracle prerequisites missing: {err}");
                return;
            }
            panic!("oracle failed: {err}");
        }
        let web: Vec<String> = String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(web.len(), docs.len());
        for (case, (doc, web_hex)) in docs.iter().zip(&web).enumerate() {
            let ours = import_json(doc).unwrap_or_else(|e| panic!("case {case}: {e}\n{doc}"));
            assert_eq!(
                &hex(&ours),
                web_hex,
                "case {case} differs from the web tool\n{doc}"
            );
        }
    }

    /// Corrupted configs never panic; anything export accepts must import back to a stable form.
    #[test]
    fn fuzz_corrupted_bytes() {
        let mut rng = Rng(0xBAD_C0DE_0000_0004);
        for case in 0..6000 {
            let mut cfg = EN04_CONFIG.to_vec();
            match rng.below(4) {
                0 => {
                    for _ in 0..1 + rng.below(4) {
                        let i = rng.below(cfg.len());
                        cfg[i] ^= 1 << rng.below(8);
                    }
                }
                1 => cfg.truncate(rng.below(cfg.len())),
                2 => {
                    let at = rng.below(cfg.len());
                    let n = 1 + rng.below(8);
                    cfg.splice(at..at, rng.bytes(n));
                }
                _ => {
                    let at = rng.below(cfg.len());
                    cfg.drain(at..(at + 1 + rng.below(8)).min(cfg.len()));
                }
            }
            if rng.below(2) == 0 && cfg.len() > 5 {
                let _ = super::super::refresh_crc(&mut cfg); // reach past the CRC gate
            }
            if let Ok(json) = export_json(&cfg) {
                let rebuilt = import_json(&json).unwrap_or_else(|e| {
                    panic!("case {case}: exported but cannot import: {e}\n{json}")
                });
                assert_eq!(export_json(&rebuilt).unwrap(), json, "case {case}");
            }
        }
    }

    /// Garbage and half-valid JSON never panic, and accepted JSON always yields a valid config.
    #[test]
    fn fuzz_corrupted_json() {
        let mut rng = Rng(0x7E57_0000_0000_0005);
        let seed = export_json(EN04_CONFIG).unwrap().into_bytes();
        for case in 0..6000 {
            let mut text = seed.clone();
            match rng.below(3) {
                0 => {
                    for _ in 0..1 + rng.below(6) {
                        let i = rng.below(text.len());
                        text[i] = rng.byte();
                    }
                }
                1 => text.truncate(rng.below(text.len())),
                _ => {
                    let at = rng.below(text.len());
                    let n = 1 + rng.below(6);
                    text.splice(at..at, rng.bytes(n));
                }
            }
            let Ok(text) = String::from_utf8(text) else {
                continue;
            };
            if let Ok(config) = import_json(&text) {
                FlexEnvelope::parse(&config)
                    .unwrap_or_else(|e| panic!("case {case}: invalid config {e:?}\n{text}"));
                let json = export_json(&config).unwrap();
                assert_eq!(import_json(&json).unwrap(), config, "case {case}");
            }
        }
    }

    #[test]
    fn rejects_unknown_fields_and_bad_values() {
        let bad = |packet: &str| import_json(&format!(r#"{{"packets":[{packet}]}}"#));
        assert!(bad(r#"{"id":"4","fields":{"nope":"1"}}"#)
            .unwrap_err()
            .contains("nope"));
        assert!(bad(r#"{"id":"4","fields":{"tx_power":"300"}}"#).is_err());
        assert!(
            bad(r#"{"id":"2","fields":{"simple_config_configured_at":"0x1000000000000"}}"#)
                .is_err()
        );
        assert!(bad(r#"{"id":"4","raw":"00","fields":{}}"#).is_err());
        assert!(bad(r#"{"id":"4"}"#).is_err());
        assert!(bad(r#"{"id":"999","raw":"00"}"#).is_err());
        assert!(import_json("{}").is_err());
        let mut crc_bad = EN04_CONFIG.to_vec();
        crc_bad[10] ^= 1;
        assert!(export_json(&crc_bad).is_err());
        let _ = config_crc;
    }
}
