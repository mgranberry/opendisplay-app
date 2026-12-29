//! Numeric constants, enum values, packet specs, and packed wire structs from the
//! pinned shared structs header (`opendisplay_structs.h`).

use std::{collections::BTreeMap, path::Path};

use crate::c_parser::{self, CPrimitive, ParseOptions};

pub struct Constants {
    pub values: BTreeMap<String, u32>,
    pub strings: BTreeMap<String, String>,
    pub value_docs: BTreeMap<String, String>,
    pub enums: Vec<ProtocolEnum>,
    pub packets: BTreeMap<u8, PacketSpec>,
    pub structs: Vec<WireStruct>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PacketSpec {
    pub id: u8,
    pub struct_name: String,
    pub required: bool,
    pub repeatable: bool,
    pub max_instances: u8,
}

pub struct ProtocolEnumMember {
    pub name: String,
    pub value: u32,
    pub doc: Option<String>,
}

pub struct ProtocolEnum {
    pub name: String,
    pub doc: Option<String>,
    pub members: Vec<ProtocolEnumMember>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Endian {
    Little,
    Big,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StructKind {
    Framing(String),
    ConfigPacket(u8),
    Message(String),
    Helper,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WireField {
    pub name: String,
    pub ty: CPrimitive,
    pub array_len: Option<usize>,
    pub offset: usize,
    pub wire_size: usize,
    pub endian: Endian,
    pub enum_type: Option<String>,
    pub doc: Option<String>,
    pub reserved: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WireStruct {
    pub name: String,
    pub kind: StructKind,
    pub wire_size: usize,
    pub doc: Option<String>,
    pub fields: Vec<WireField>,
}

pub fn parse(source: &str, path: &Path) -> Result<Constants, Box<dyn std::error::Error>> {
    let parsed = c_parser::parse_header(
        source,
        path,
        ParseOptions {
            macro_prefix: Some("OD_"),
            allowed_empty_guard: None,
            reject_conditionals: true,
        },
    )?;

    let enums = parsed
        .enums
        .into_iter()
        .map(|e| ProtocolEnum {
            name: e.name,
            doc: e.doc.as_deref().and_then(c_parser::extract_doc_tag),
            members: e
                .members
                .into_iter()
                .map(|m| ProtocolEnumMember {
                    name: m.name,
                    value: m.value,
                    doc: m.doc,
                })
                .collect(),
        })
        .collect();

    let packets = parse_packet_specs(source, path)?;

    let mut structs = Vec::new();
    for s in parsed.structs {
        let doc_raw = s.doc.as_deref().unwrap_or("");
        let (kind, default_endian) = parse_struct_header_tags(doc_raw);
        let struct_doc = c_parser::extract_doc_tag(doc_raw);

        let mut fields = Vec::with_capacity(s.fields.len());
        for f in s.fields {
            let fdoc_raw = f.doc.as_deref().unwrap_or("");
            let (endian, enum_type, reserved) = parse_field_tags(fdoc_raw, default_endian);
            let field_doc = c_parser::extract_doc_tag(fdoc_raw);
            fields.push(WireField {
                name: f.name,
                ty: f.ty,
                array_len: f.array_len,
                offset: f.offset,
                wire_size: f.wire_size,
                endian,
                enum_type,
                doc: field_doc,
                reserved,
            });
        }

        structs.push(WireStruct {
            name: s.name,
            kind,
            wire_size: s.wire_size,
            doc: struct_doc,
            fields,
        });
    }

    Ok(Constants {
        values: parsed.values,
        strings: parsed.strings,
        value_docs: parsed.value_docs,
        enums,
        packets,
        structs,
    })
}

fn parse_struct_header_tags(doc: &str) -> (StructKind, Endian) {
    let header = doc.split("@doc").next().unwrap_or(doc);
    let tokens: Vec<&str> = header.split_whitespace().collect();
    let mut kind = StructKind::Helper;
    let mut endian = Endian::Little;

    let mut i = 0;
    while i < tokens.len() {
        match tokens[i] {
            "@packet" => {
                if let Some(val) = tokens.get(i + 1).copied() {
                    if let Some(hex) = val.strip_prefix("0x").or_else(|| val.strip_prefix("0X")) {
                        if let Ok(id) = u8::from_str_radix(hex, 16) {
                            kind = StructKind::ConfigPacket(id);
                        }
                    } else if matches!(val, "outer" | "single" | "single-ex") {
                        kind = StructKind::Framing(val.to_owned());
                    }
                }
                i += 2;
            }
            "@message" => {
                if let Some(val) = tokens.get(i + 1).copied() {
                    kind = StructKind::Message(val.to_owned());
                }
                i += 2;
            }
            "@endian" => {
                if let Some(val) = tokens.get(i + 1).copied() {
                    endian = match val {
                        "be" => Endian::Big,
                        _ => Endian::Little,
                    };
                }
                i += 2;
            }
            _ => {
                i += 1;
            }
        }
    }

    (kind, endian)
}

fn parse_field_tags(doc: &str, default_endian: Endian) -> (Endian, Option<String>, bool) {
    let header = doc.split("@doc").next().unwrap_or(doc);
    let tokens: Vec<&str> = header.split_whitespace().collect();
    let mut endian = default_endian;
    let mut enum_type = None;
    let mut reserved = false;

    let mut i = 0;
    while i < tokens.len() {
        match tokens[i] {
            "@endian" => {
                if let Some(val) = tokens.get(i + 1).copied() {
                    endian = match val {
                        "be" => Endian::Big,
                        _ => Endian::Little,
                    };
                }
                i += 2;
            }
            "@enum" => {
                if let Some(val) = tokens.get(i + 1).copied() {
                    enum_type = Some(val.to_owned());
                }
                i += 2;
            }
            "@reserved" => {
                reserved = true;
                i += 1;
            }
            _ => {
                i += 1;
            }
        }
    }

    (endian, enum_type, reserved)
}

fn parse_packet_specs(
    source: &str,
    path: &Path,
) -> Result<BTreeMap<u8, PacketSpec>, Box<dyn std::error::Error>> {
    let mut packets = BTreeMap::new();
    let mut active_doc: Option<(usize, String)> = None;

    for (line_index, line) in source.lines().enumerate() {
        let line_number = line_index + 1;
        let trimmed = line.trim();
        if let Some((start_line, ref mut buf)) = active_doc {
            if let Some(end) = trimmed.find("*/") {
                buf.push(' ');
                buf.push_str(&trimmed[..end]);
                let doc = buf.clone();
                active_doc = None;
                if let Some(spec) = parse_packet_doc(&doc, path, start_line)? {
                    if packets.insert(spec.id, spec.clone()).is_some() {
                        return Err(format!(
                            "{}:{start_line}: duplicate @packet {:#04x} ({})",
                            path.display(),
                            spec.id,
                            spec.struct_name
                        )
                        .into());
                    }
                }
            } else {
                buf.push(' ');
                buf.push_str(trimmed.trim_start_matches('*').trim());
            }
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("/**") {
            if let Some(end) = rest.find("*/") {
                if let Some(spec) = parse_packet_doc(&rest[..end], path, line_number)? {
                    if packets.insert(spec.id, spec.clone()).is_some() {
                        return Err(format!(
                            "{}:{line_number}: duplicate @packet {:#04x} ({})",
                            path.display(),
                            spec.id,
                            spec.struct_name
                        )
                        .into());
                    }
                }
            } else {
                active_doc = Some((line_number, rest.trim().to_owned()));
            }
        }
    }
    if let Some((start_line, _)) = active_doc {
        return Err(format!(
            "{}:{start_line}: unterminated /** doc comment",
            path.display()
        )
        .into());
    }
    Ok(packets)
}

fn parse_packet_doc(
    doc: &str,
    path: &Path,
    line_number: usize,
) -> Result<Option<PacketSpec>, Box<dyn std::error::Error>> {
    // Only inspect header annotations before `@doc` prose so prose examples never confuse parsing.
    let header = doc.split("@doc").next().unwrap_or(doc);
    let tokens: Vec<&str> = header.split_whitespace().collect();
    let mut struct_name: Option<&str> = None;
    let mut packet_id: Option<u8> = None;
    let mut required = false;
    let mut repeatable = false;
    let mut max_instances: Option<u8> = None;

    let mut i = 0;
    while i < tokens.len() {
        match tokens[i] {
            "@struct" => {
                struct_name = tokens.get(i + 1).copied();
                i += 2;
            }
            "@packet" => {
                let raw = tokens.get(i + 1).copied().ok_or_else(|| {
                    format!("{}:{line_number}: @packet missing value", path.display())
                })?;
                if let Some(hex) = raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
                    let parsed = u8::from_str_radix(hex, 16).map_err(|_| {
                        format!("{}:{line_number}: invalid @packet ID {raw}", path.display())
                    })?;
                    if packet_id.replace(parsed).is_some() {
                        return Err(format!(
                            "{}:{line_number}: duplicate @packet in one doc comment",
                            path.display()
                        )
                        .into());
                    }
                } else if !matches!(raw, "outer" | "single" | "single-ex") {
                    return Err(format!(
                        "{}:{line_number}: unsupported @packet value {raw}",
                        path.display()
                    )
                    .into());
                }
                i += 2;
            }
            "@required" => {
                required = true;
                i += 1;
            }
            "@repeatable" => {
                repeatable = true;
                let max_tok = tokens
                    .get(i + 1)
                    .copied()
                    .and_then(|t| t.strip_prefix("max="));
                let raw_max = max_tok.ok_or_else(|| {
                    format!(
                        "{}:{line_number}: @repeatable must declare max=N",
                        path.display()
                    )
                })?;
                let parsed = raw_max.parse::<u8>().map_err(|_| {
                    format!(
                        "{}:{line_number}: invalid @repeatable max={raw_max}",
                        path.display()
                    )
                })?;
                if parsed == 0 {
                    return Err(format!(
                        "{}:{line_number}: @repeatable max must be >= 1",
                        path.display()
                    )
                    .into());
                }
                max_instances = Some(parsed);
                i += 2;
            }
            _ => {
                i += 1;
            }
        }
    }

    let Some(id) = packet_id else {
        return Ok(None);
    };
    let struct_name = struct_name
        .ok_or_else(|| {
            format!(
                "{}:{line_number}: @packet {id:#04x} missing @struct name",
                path.display()
            )
        })?
        .to_owned();
    let max_instances = match (repeatable, max_instances) {
        (true, Some(max)) => max,
        (false, None) => 1,
        _ => unreachable!(),
    };
    Ok(Some(PacketSpec {
        id,
        struct_name,
        required,
        repeatable,
        max_instances,
    }))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{parse, Endian, StructKind};

    #[test]
    fn discovers_new_enum_members_and_numeric_macros() {
        let source = r#"
enum FutureWireValue {
    OD_TEST_FIRST = 0x02,
    OD_TEST_NEXT,
};
enum FutureAliasValue {
    OD_TEST_VALUE_U = 7,
};
#define OD_TEST_FLAG (1u << 3)
#define OD_TEST_MASK (OD_TEST_FLAG | OD_TEST_NEXT)
#define OD_TEST_CHAINED_SHIFT (1u << 2u << 1u)
#define OD_TEST_OCTAL 010u
#define OD_TEST_ALIAS OD_TEST_VALUE_U
#define OD_TEST_VERSION_STR "test"
"#;
        let constants = parse(source, Path::new("fixture.h")).unwrap();

        assert_eq!(constants.values.get("OD_TEST_FIRST"), Some(&2));
        assert_eq!(constants.values.get("OD_TEST_NEXT"), Some(&3));
        assert_eq!(constants.values.get("OD_TEST_FLAG"), Some(&8));
        assert_eq!(constants.values.get("OD_TEST_MASK"), Some(&11));
        assert_eq!(constants.values.get("OD_TEST_CHAINED_SHIFT"), Some(&8));
        assert_eq!(constants.values.get("OD_TEST_OCTAL"), Some(&8));
        assert_eq!(constants.values.get("OD_TEST_ALIAS"), Some(&7));
        assert_eq!(
            constants
                .strings
                .get("OD_TEST_VERSION_STR")
                .map(String::as_str),
            Some("test")
        );
    }

    #[test]
    fn rejects_unsupported_numeric_declarations_instead_of_skipping_them() {
        let source = "#define OD_TEST_VALUE (left + right)\n";
        assert!(parse(source, Path::new("fixture.h")).is_err());
    }

    #[test]
    fn rejects_overflowing_bit_masks() {
        let source = "#define OD_TEST_VALUE (0x80000000u << 1)\n";
        assert!(parse(source, Path::new("fixture.h")).is_err());
    }

    #[test]
    fn ignores_multiline_comments_and_rejects_conditional_protocol_values() {
        let commented =
            "/*\n#define OD_GHOST 1\nenum Ghost { OD_GHOST_MEMBER = 1 };\n*/\n#define OD_LIVE 2\n";
        let constants = parse(commented, Path::new("fixture.h")).unwrap();
        assert_eq!(constants.values.get("OD_LIVE"), Some(&2));
        assert!(!constants.values.contains_key("OD_GHOST"));
        let conditional =
            "#ifndef FIXTURE_H\n#define FIXTURE_H\n#if 0\n#define OD_DISABLED 1\n#endif\n#endif\n";
        assert!(parse(conditional, Path::new("fixture.h")).is_err());
        let spaced_directives = "#ifndef FIXTURE_H\n#define FIXTURE_H\n# if 0\n#define OD_DISABLED 1\n# endif\n#endif\n";
        assert!(parse(spaced_directives, Path::new("fixture.h")).is_err());
        let unguarded_conditional = "#if 0\n#define OD_DISABLED 1\n#endif\n";
        assert!(parse(unguarded_conditional, Path::new("fixture.h")).is_err());
        let after_include_guard =
            "#ifndef FIXTURE_H\n#define FIXTURE_H\n#endif\n#if 0\n#define OD_DISABLED 1\n#endif\n";
        assert!(parse(after_include_guard, Path::new("fixture.h")).is_err());
    }

    #[test]
    fn parses_packet_required_and_repeatable_metadata() {
        let source = r#"
/** @packet outer  @doc "ignored framing struct" */
/** @struct SystemConfig  @packet 0x01  @required
 *  @doc "example @repeatable max=99 inside doc prose is ignored" */
/** @struct DisplayConfig  @packet 0x20  @repeatable max=4
 *  @doc "repeatable display" */
/** @struct WifiConfig  @packet 0x26
 *  @doc "optional singleton" */
/** @struct DisplayModeHead  @packet 0xAE  @repeatable max=32  @since 1.6
 *  @doc "extended repeatable" */
"#;
        let constants = parse(source, Path::new("fixture.h")).unwrap();
        assert_eq!(constants.packets.len(), 4);

        let sys = &constants.packets[&0x01];
        assert_eq!(sys.struct_name, "SystemConfig");
        assert!(sys.required);
        assert!(!sys.repeatable);
        assert_eq!(sys.max_instances, 1);

        let disp = &constants.packets[&0x20];
        assert!(!disp.required);
        assert!(disp.repeatable);
        assert_eq!(disp.max_instances, 4);

        let wifi = &constants.packets[&0x26];
        assert!(!wifi.required);
        assert!(!wifi.repeatable);
        assert_eq!(wifi.max_instances, 1);

        let mode = &constants.packets[&0xAE];
        assert!(!mode.required);
        assert!(mode.repeatable);
        assert_eq!(mode.max_instances, 32);

        let missing_max = "/** @struct Bad  @packet 0x20  @repeatable\n * @doc \"bad\" */\n";
        assert!(parse(missing_max, Path::new("fixture.h")).is_err());
        let zero_max = "/** @struct Bad  @packet 0x20  @repeatable max=0\n * @doc \"bad\" */\n";
        assert!(parse(zero_max, Path::new("fixture.h")).is_err());
        let unterminated = "/** @struct Bad  @packet 0x20\n * @doc \"oops\"\n";
        assert!(parse(unterminated, Path::new("fixture.h")).is_err());
        let non_hex_packet = "/** @struct Bad  @packet 32  @doc \"typo\" */\n";
        assert!(parse(non_hex_packet, Path::new("fixture.h")).is_err());
        let dup_in_block = "/** @struct Bad  @packet 0x20  @packet 0x21  @doc \"dup\" */\n";
        assert!(parse(dup_in_block, Path::new("fixture.h")).is_err());
    }

    #[test]
    fn extracts_message_structs_with_endianness_and_enum_tags() {
        let source = r#"
/** @struct PartialWriteStartHeader  @message CMD_PARTIAL_WRITE_START  @endian be
 *  @doc "Big-endian partial write header." */
struct PartialWriteStartHeader {
    uint8_t  flags;    /**< @doc "partial-write flags" */
    uint32_t old_etag; /**< @endian be @doc "etag currently displayed" */
    uint16_t x;        /**< @endian be @doc "region left edge" */
} __attribute__((packed));
OD_STATIC_ASSERT(sizeof(struct PartialWriteStartHeader) == 7, "size");
"#;
        let parsed = parse(source, Path::new("fixture.h")).unwrap();
        assert_eq!(parsed.structs.len(), 1);
        let s = &parsed.structs[0];
        assert_eq!(
            s.kind,
            StructKind::Message("CMD_PARTIAL_WRITE_START".to_owned())
        );
        assert_eq!(s.wire_size, 7);
        assert_eq!(s.fields[1].endian, Endian::Big);
        assert_eq!(s.fields[1].offset, 1);
        assert_eq!(s.fields[2].offset, 5);
    }
}
