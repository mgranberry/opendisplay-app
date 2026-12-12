//! Parsing and validation for numeric and string constants in the pinned protocol header.

use std::collections::BTreeMap;

pub struct Constants {
    pub values: BTreeMap<String, u32>,
    pub strings: BTreeMap<String, String>,
}

pub fn parse(
    source: &str,
    path: &std::path::Path,
) -> Result<Constants, Box<dyn std::error::Error>> {
    let mut values = BTreeMap::<String, u32>::new();
    let mut strings = BTreeMap::<String, String>::new();
    for (index, line) in source.lines().enumerate() {
        let Some(directive) = line.trim_start().strip_prefix('#') else {
            continue;
        };
        let directive = directive.trim_start();
        let Some(rest) = directive.strip_prefix("define") else {
            continue;
        };
        if !rest.starts_with(char::is_whitespace) {
            continue;
        }
        let declaration = rest
            .split_once("/*")
            .map_or(rest, |(before, _)| before)
            .trim();
        let mut parts = declaration.split_whitespace();
        let Some(name) = parts.next() else { continue };
        if !name
            .bytes()
            .enumerate()
            .all(|(i, b)| b == b'_' || b.is_ascii_alphabetic() || (i > 0 && b.is_ascii_digit()))
        {
            return Err(format!(
                "{}:{}: unsupported macro name {name}",
                path.display(),
                index + 1
            )
            .into());
        }
        let Some(raw) = parts.next() else {
            if name == "OPENDISPLAY_PROTOCOL_H" {
                continue;
            }
            return Err(
                format!("{}:{}: missing value for {name}", path.display(), index + 1).into(),
            );
        };
        if parts.next().is_some() {
            return Err(format!(
                "{}:{}: unsupported declaration for {name}",
                path.display(),
                index + 1
            )
            .into());
        }
        if raw.starts_with('"') {
            if raw.len() < 2 || !raw.ends_with('"') {
                return Err(format!(
                    "{}:{}: unterminated string for {name}",
                    path.display(),
                    index + 1
                )
                .into());
            }
            let value = &raw[1..raw.len() - 1];
            if value.contains(['\\', '"'])
                || values.contains_key(name)
                || strings.insert(name.to_owned(), value.to_owned()).is_some()
            {
                return Err(format!(
                    "{}:{}: invalid or duplicate string definition {name}",
                    path.display(),
                    index + 1
                )
                .into());
            }
            continue;
        }
        let value = parse_integer_literal(raw)
            .or_else(|| values.get(raw).copied())
            .ok_or_else(|| {
                format!(
                    "{}:{}: unsupported value {raw} for {name}",
                    path.display(),
                    index + 1
                )
            })?;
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
                index + 1
            )
            .into());
        }
        if strings.contains_key(name) || values.insert(name.to_owned(), value).is_some() {
            return Err(format!(
                "{}:{}: duplicate definition {name}",
                path.display(),
                index + 1
            )
            .into());
        }
    }
    for (name, value) in pipe_response_flags(source)? {
        if values.insert(name.to_owned(), value).is_some() {
            return Err(format!(
                "{}: duplicate derived Pipe response flag {name}",
                path.display()
            )
            .into());
        }
    }
    Ok(Constants { values, strings })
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

fn parse_integer_literal(raw: &str) -> Option<u32> {
    let literal = raw.trim_end_matches(['u', 'U', 'l', 'L']);
    if let Some(hex) = literal
        .strip_prefix("0x")
        .or_else(|| literal.strip_prefix("0X"))
    {
        u32::from_str_radix(hex, 16).ok()
    } else if literal.bytes().all(|byte| byte.is_ascii_digit()) {
        literal.parse().ok()
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_integer_literal, pipe_response_flags};

    #[test]
    fn integer_literals_are_bounded_to_u32() {
        assert_eq!(parse_integer_literal("0xffffffffu"), Some(u32::MAX));
        assert_eq!(parse_integer_literal("4294967295UL"), Some(u32::MAX));
        assert_eq!(parse_integer_literal("0x100000000u"), None);
        assert_eq!(parse_integer_literal("4294967296"), None);
        assert_eq!(parse_integer_literal("OTHER_CONSTANT"), None);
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
