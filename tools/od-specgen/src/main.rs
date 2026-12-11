mod tlv;
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, env, fs, path::PathBuf, process::ExitCode};

fn main() -> ExitCode {
    if let Err(error) = run() {
        eprintln!("{error}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args().skip(1);
    match args.next().as_deref() {
        None | Some("help") => {
            println!("Usage: cargo xtask sync-spec [--check]\n\nGenerates or checks Rust wire and TLV codecs and Quint constants.");
            Ok(())
        }
        Some("sync-spec") => match (args.next().as_deref(), args.next()) {
            (None, None) => generate(false),
            (Some("--check"), None) => generate(true),
            _ => Err("Usage: cargo xtask sync-spec [--check]".into()),
        },
        _ => Err("Unknown command or arguments. Run cargo xtask help.".into()),
    }
}

fn generate(check: bool) -> Result<(), Box<dyn std::error::Error>> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let path = root.join("upstream/opendisplay-protocol/src/opendisplay_protocol.h");
    if check {
        check_input_hashes(&root)?;
    }
    let bytes = fs::read(&path)?;
    let header = std::str::from_utf8(&bytes)?;
    let mut values = BTreeMap::<String, u32>::new();
    let mut strings = BTreeMap::<String, String>::new();
    for (index, line) in header.lines().enumerate() {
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
        let declaration = rest.split("/*").next().unwrap().trim();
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
    let digest = Sha256::digest(&bytes);
    let hash = digest
        .chunks(16)
        .map(|chunk| {
            format!(
                "    {},\n",
                chunk
                    .iter()
                    .map(|byte| format!("0x{byte:02x}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })
        .collect::<String>();
    let mut rust = format!("// Generated by cargo xtask sync-spec. Do not edit.\n\npub const HEADER_SHA256: [u8; 32] = [\n{hash}];\n\n");
    rust.push_str("#[derive(Clone, Copy, Debug, PartialEq, Eq)]\npub struct CommandOpcode(pub u16);\n#[derive(Clone, Copy, Debug, PartialEq, Eq)]\npub struct PipeNackCode(pub u8);\n#[derive(Clone, Copy, Debug, PartialEq, Eq)]\npub struct AuthStatus(pub u8);\n\n");
    let mut quint = String::from(
        "// Generated by cargo xtask sync-spec. Do not edit.\nmodule generated_constants {\n",
    );
    for (name, value) in values {
        rust.push_str(&format!("pub const {name}: u32 = {value};\n"));
        quint.push_str(&format!("  pure val {name} = {value}\n"));
    }
    for (name, value) in strings {
        rust.push_str(&format!("pub const {name}: &str = {value:?};\n"));
    }
    quint.push_str("}\n");
    let rust_path = root.join("crates/od-proto/src/generated/wire_constants.rs");
    let quint_path = root.join("specs/generated_constants.qnt");
    let tlv_path = root.join("crates/od-proto/src/generated/tlv_schema.rs");
    let tlv = tlv::generate(&fs::read_to_string(
        root.join("upstream/opendisplay.org/httpdocs/firmware/toolbox/config.yaml"),
    )?)?;
    for (path, generated) in [(rust_path, rust), (quint_path, quint), (tlv_path, tlv)] {
        if check {
            match fs::read(&path) {
                Ok(existing) if existing == generated.as_bytes() => {}
                Ok(_) => {
                    return Err(
                        format!("{} differs; run cargo xtask sync-spec", path.display()).into(),
                    )
                }
                Err(error) => {
                    return Err(
                        format!("{}: {error}; run cargo xtask sync-spec", path.display()).into(),
                    )
                }
            }
        } else {
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(path, generated)?;
        }
    }
    Ok(())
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

fn check_input_hashes(root: &std::path::Path) -> Result<(), Box<dyn std::error::Error>> {
    let manifest = fs::read_to_string(root.join("vendor/SHA256SUMS"))?;
    let expected_paths = [
        "upstream/opendisplay-protocol/src/opendisplay_protocol.h",
        "upstream/opendisplay.org/httpdocs/firmware/toolbox/config.yaml",
    ];
    let mut entries = BTreeMap::new();
    for (line_number, line) in manifest.lines().enumerate() {
        let (hash, path) = line
            .split_once("  ")
            .ok_or_else(|| format!("vendor/SHA256SUMS:{}: invalid entry", line_number + 1))?;
        if hash.len() != 64
            || !hash.bytes().all(|b| b.is_ascii_hexdigit())
            || !expected_paths.contains(&path)
            || entries.insert(path, hash).is_some()
        {
            return Err(format!(
                "vendor/SHA256SUMS:{}: invalid or duplicate entry",
                line_number + 1
            )
            .into());
        }
    }
    for path in expected_paths {
        let expected = entries
            .get(path)
            .ok_or_else(|| format!("vendor/SHA256SUMS: missing {path}"))?;
        let actual = format!("{:x}", Sha256::digest(fs::read(root.join(path))?));
        if !expected.eq_ignore_ascii_case(&actual) {
            return Err(
                format!("{path}: SHA-256 mismatch (expected {expected}, got {actual})").into(),
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::parse_integer_literal;

    #[test]
    fn integer_literals_are_bounded_to_u32() {
        assert_eq!(parse_integer_literal("0xffffffffu"), Some(u32::MAX));
        assert_eq!(parse_integer_literal("4294967295UL"), Some(u32::MAX));
        assert_eq!(parse_integer_literal("0x100000000u"), None);
        assert_eq!(parse_integer_literal("4294967296"), None);
        assert_eq!(parse_integer_literal("OTHER_CONSTANT"), None);
    }
}
