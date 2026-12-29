//! Parsing and validation for numeric and string constants in the pinned protocol header.

use std::collections::BTreeMap;

use crate::c_parser::{self, ParseOptions};

pub struct Constants {
    pub values: BTreeMap<String, u32>,
    pub strings: BTreeMap<String, String>,
    pub value_docs: BTreeMap<String, String>,
}

pub fn parse(
    source: &str,
    path: &std::path::Path,
) -> Result<Constants, Box<dyn std::error::Error>> {
    let parsed = c_parser::parse_header(
        source,
        path,
        ParseOptions {
            macro_prefix: None,
            allowed_empty_guard: Some("OPENDISPLAY_PROTOCOL_H"),
            reject_conditionals: false,
        },
    )?;

    for def in &parsed.defines {
        let c_parser::CDefineValue::Integer(value) = def.value else {
            continue;
        };
        let name = def.name.as_str();
        let max = if name.starts_with("CMD_") {
            u16::MAX as u32
        } else if name.starts_with("AUTH_STATUS_")
            || name.starts_with("OD_ERR_PIPE_")
            || name.starts_with("RESP_")
        {
            u8::MAX as u32
        } else {
            u32::MAX
        };
        if value > max {
            return Err(format!(
                "{}:{}: value for {name} exceeds its wire width (maximum {max})",
                path.display(),
                def.line
            )
            .into());
        }
    }

    let mut values = parsed.values;
    for (name, value) in pipe_response_flags(source)? {
        if values.insert(name.to_owned(), value).is_some() {
            return Err(format!(
                "{}: duplicate derived Pipe response flag {name}",
                path.display()
            )
            .into());
        }
    }

    Ok(Constants {
        values,
        strings: parsed.strings,
        value_docs: parsed.value_docs,
    })
}

// The pinned header documents these response bits in the START command comment,
// but does not define macros. Parse the bit positions and reject documentation
// changes that would make their meaning ambiguous.
fn pipe_response_flags(
    source: &str,
) -> Result<[(&'static str, u32); 2], Box<dyn std::error::Error>> {
    let block = source
        .split_once("@name: CMD_PIPE_WRITE_START")
        .and_then(|(_, rest)| rest.split_once("#define CMD_PIPE_WRITE_START"))
        .map(|(comment, _)| comment)
        .ok_or("missing Pipe START documentation")?;
    let normalized = block
        .lines()
        .map(|line| line.trim().trim_start_matches('*').trim())
        .collect::<Vec<_>>()
        .join(" ");
    let flags = normalized
        .split_once("resp_flags bit")
        .and_then(|(_, tail)| tail.split_once("@errors:"))
        .map(|(text, _)| format!("bit{text}"))
        .ok_or("missing Pipe response flag documentation")?;
    let mut selective = None;
    let mut partial = None;
    for entry in flags.split(',') {
        let (bit, meaning) = entry
            .trim()
            .split_once('=')
            .ok_or("invalid Pipe response flag")?;
        let position: u32 = bit
            .trim()
            .strip_prefix("bit")
            .ok_or("invalid Pipe response flag bit")?
            .parse()?;
        let mask = 1u32
            .checked_shl(position)
            .filter(|_| position < 8)
            .ok_or("Pipe response flag exceeds wire byte")?;
        let meaning = meaning.trim().split('.').next().unwrap_or("");
        match meaning {
            "selective-repeat supported" if selective.replace(mask).is_none() => {}
            "partial accepted" if partial.replace(mask).is_none() => {}
            _ => return Err("unrecognized or duplicate Pipe response flag".into()),
        }
    }
    let selective = selective.ok_or("missing selective-repeat response flag")?;
    let partial = partial.ok_or("missing partial response flag")?;
    if selective == partial {
        return Err("overlapping Pipe response flags".into());
    }
    Ok([
        ("PIPE_RESP_FLAG_SELECTIVE_REPEAT", selective),
        ("PIPE_RESP_FLAG_PARTIAL_ACCEPTED", partial),
    ])
}

#[cfg(test)]
mod tests {
    use super::pipe_response_flags;
    use crate::c_parser::parse_c_integer_literal;

    #[test]
    fn integer_literals_are_bounded_to_u32() {
        assert_eq!(parse_c_integer_literal("0xffffffffu"), Some(u32::MAX));
        assert_eq!(parse_c_integer_literal("4294967295UL"), Some(u32::MAX));
        assert_eq!(parse_c_integer_literal("0x100000000u"), None);
        assert_eq!(parse_c_integer_literal("4294967296"), None);
        assert_eq!(parse_c_integer_literal("OTHER_CONSTANT"), None);
    }

    #[test]
    fn pipe_response_bits_follow_documentation_and_reject_ambiguity() {
        let source = "@name: CMD_PIPE_WRITE_START\n * resp_flags bit3 = selective-repeat supported, bit5 = partial\n * accepted. Device echoes its negotiated maxima.\n * @errors: none\n#define CMD_PIPE_WRITE_START 0x80";
        assert_eq!(
            pipe_response_flags(source).unwrap(),
            [
                ("PIPE_RESP_FLAG_SELECTIVE_REPEAT", 8),
                ("PIPE_RESP_FLAG_PARTIAL_ACCEPTED", 32)
            ]
        );
        assert!(pipe_response_flags(&source.replace("partial", "unknown")).is_err());
        assert!(pipe_response_flags(&source.replace("bit5", "bit3")).is_err());
    }
}
