//! Numeric constants and enum values from the pinned shared structs header.

use std::{collections::BTreeMap, path::Path};

pub struct Constants {
    pub values: BTreeMap<String, u32>,
    pub strings: BTreeMap<String, String>,
    pub enums: Vec<ProtocolEnum>,
}

pub struct ProtocolEnum {
    pub name: String,
    pub members: Vec<(String, u32)>,
}

pub fn parse(source: &str, path: &Path) -> Result<Constants, Box<dyn std::error::Error>> {
    let mut values = BTreeMap::new();
    let mut strings = BTreeMap::new();
    let mut enums = Vec::new();
    let mut current_enum: Option<ProtocolEnum> = None;
    let mut enum_next_value = 0;
    let mut in_block_comment = false;
    let mut conditional_depth = 0usize;
    let mut first_directive_seen = false;
    let mut include_guard_candidate = None;
    let mut has_include_guard = false;

    for (line_index, line) in source.lines().enumerate() {
        let line_number = line_index + 1;
        let uncommented = strip_comments(line, &mut in_block_comment);
        let code = uncommented.trim();
        let directive = code
            .strip_prefix('#')
            .map(str::trim_start)
            .filter(|directive| !directive.is_empty());
        let mut definition = None;
        if let Some(directive) = directive {
            let mut parts = directive.split_whitespace();
            let keyword = parts.next().unwrap_or_default();
            let argument = parts.next().unwrap_or_default();
            match keyword {
                "if" | "ifdef" => {
                    first_directive_seen = true;
                    conditional_depth += 1;
                    continue;
                }
                "ifndef" => {
                    if !first_directive_seen && conditional_depth == 0 {
                        include_guard_candidate = Some(argument.to_owned());
                    }
                    first_directive_seen = true;
                    conditional_depth += 1;
                    continue;
                }
                "endif" => {
                    conditional_depth = conditional_depth.saturating_sub(1);
                    if conditional_depth == 0 {
                        include_guard_candidate = None;
                        has_include_guard = false;
                    }
                    continue;
                }
                "else" | "elif" => {
                    if conditional_depth == 1 {
                        include_guard_candidate = None;
                        has_include_guard = false;
                    }
                    continue;
                }
                "define" => {
                    first_directive_seen = true;
                    if conditional_depth == 1
                        && include_guard_candidate.as_deref() == Some(argument)
                    {
                        has_include_guard = true;
                    }
                    definition = Some(directive["define".len()..].trim_start());
                }
                _ => {
                    first_directive_seen = true;
                    continue;
                }
            }
        }
        let conditional_declaration =
            conditional_depth > 0 && !(conditional_depth == 1 && has_include_guard);
        if current_enum.is_some() && conditional_declaration && !code.is_empty() {
            return Err(format!(
                "{}:{line_number}: conditional enum members are unsupported",
                path.display()
            )
            .into());
        }
        if code.starts_with("enum ") {
            if conditional_declaration {
                return Err(format!(
                    "{}:{line_number}: conditional enum declarations are unsupported",
                    path.display()
                )
                .into());
            }
            let enum_name = enum_declaration(code).ok_or_else(|| {
                format!(
                    "{}:{line_number}: unsupported enum declaration",
                    path.display()
                )
            })?;
            current_enum = Some(ProtocolEnum {
                name: enum_name.to_owned(),
                members: Vec::new(),
            });
            enum_next_value = 0;
            continue;
        }
        if current_enum.is_some() {
            if code.starts_with("};") {
                enums.push(current_enum.take().expect("active enum"));
                continue;
            }
            if code.is_empty() || code == "{" || code == "}" {
                continue;
            }
            let member = code.trim_end_matches(',').trim();
            let enum_name = current_enum.as_ref().expect("active enum").name.clone();
            let (name, value) = match member.split_once('=') {
                Some((name, expression)) => (
                    name.trim(),
                    parse_expression(expression.trim(), &values).map_err(|error| {
                        format!("{}:{line_number}: {enum_name}: {error}", path.display())
                    })?,
                ),
                None => (member, enum_next_value),
            };
            insert(&mut values, name, value, path, line_number)?;
            current_enum
                .as_mut()
                .expect("active enum")
                .members
                .push((name.to_owned(), value));
            enum_next_value = value
                .checked_add(1)
                .ok_or_else(|| format!("{}:{line_number}: enum overflow", path.display()))?;
            continue;
        }

        let Some(definition) = definition else {
            continue;
        };
        let definition = definition.trim_start();
        let Some((name, expression)) = definition.split_once(char::is_whitespace) else {
            if definition.starts_with("OD_") {
                return Err(format!(
                    "{}:{line_number}: missing value for {definition}",
                    path.display()
                )
                .into());
            }
            continue;
        };
        if !name.starts_with("OD_") || name.contains('(') {
            continue;
        }
        if conditional_declaration {
            return Err(format!(
                "{}:{line_number}: conditional protocol constants are unsupported",
                path.display()
            )
            .into());
        }
        let expression = expression.trim();
        if expression.starts_with('"') {
            let string = expression
                .strip_prefix('"')
                .and_then(|value| value.strip_suffix('"'))
                .filter(|value| !value.contains(['\\', '"']))
                .ok_or_else(|| {
                    format!(
                        "{}:{line_number}: unsupported string for {name}",
                        path.display()
                    )
                })?;
            if strings.insert(name.to_owned(), string.to_owned()).is_some() {
                return Err(format!("{}:{line_number}: duplicate {name}", path.display()).into());
            }
            continue;
        }
        let value = parse_expression(expression.trim(), &values)
            .map_err(|error| format!("{}:{line_number}: {name}: {error}", path.display()))?;
        insert(&mut values, name, value, path, line_number)?;
    }

    if let Some(enum_name) = current_enum.map(|current| current.name) {
        return Err(format!("{}: unterminated enum {enum_name}", path.display()).into());
    }
    Ok(Constants {
        values,
        strings,
        enums,
    })
}

fn strip_comments(line: &str, in_block_comment: &mut bool) -> String {
    let mut output = String::new();
    let mut chars = line.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;
    while let Some(character) = chars.next() {
        if *in_block_comment {
            if character == '*' && chars.peek() == Some(&'/') {
                chars.next();
                *in_block_comment = false;
            }
            continue;
        }
        if in_string {
            output.push(character);
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == '"' {
                in_string = false;
            }
            continue;
        }
        if character == '"' {
            output.push(character);
            in_string = true;
        } else if character == '/' && chars.peek() == Some(&'*') {
            if !output.chars().last().is_some_and(char::is_whitespace) {
                output.push(' ');
            }
            chars.next();
            *in_block_comment = true;
        } else if character == '/' && chars.peek() == Some(&'/') {
            break;
        } else {
            output.push(character);
        }
    }
    output
}

fn enum_declaration(line: &str) -> Option<&str> {
    let declaration = line.strip_prefix("enum ")?;
    let (name, brace) = declaration.split_once('{')?;
    (brace.trim().is_empty()).then_some(name.trim())
}

fn insert(
    values: &mut BTreeMap<String, u32>,
    name: &str,
    value: u32,
    path: &Path,
    line_number: usize,
) -> Result<(), Box<dyn std::error::Error>> {
    if values.insert(name.to_owned(), value).is_some() {
        return Err(format!("{}:{line_number}: duplicate {name}", path.display()).into());
    }
    Ok(())
}

fn parse_expression(
    expression: &str,
    known_values: &BTreeMap<String, u32>,
) -> Result<u32, Box<dyn std::error::Error>> {
    let expression = expression.trim().trim_end_matches(',').trim();
    let expression = strip_outer_parentheses(expression);
    for operator in ["|", "^", "&"] {
        if let Some((left, right)) = split_top_level(expression, operator) {
            let left = parse_expression(left, known_values)?;
            let right = parse_expression(right, known_values)?;
            return match operator {
                "|" => Ok(left | right),
                "^" => Ok(left ^ right),
                "&" => Ok(left & right),
                _ => unreachable!(),
            };
        }
    }
    if let Some((left, operator, right)) = split_top_level_last_shift(expression) {
        let left = parse_expression(left, known_values)?;
        let right = parse_expression(right, known_values)?;
        let shifted = match operator {
            "<<" => {
                let shifted = left
                    .checked_shl(right)
                    .ok_or_else(|| format!("invalid shift in {expression}"))?;
                if (shifted >> right) != left {
                    return Err(format!("shift overflows in {expression}").into());
                }
                shifted
            }
            ">>" => left
                .checked_shr(right)
                .ok_or_else(|| format!("invalid shift in {expression}"))?,
            _ => unreachable!(),
        };
        return Ok(shifted);
    }
    if !expression
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_digit)
    {
        return known_values
            .get(expression)
            .copied()
            .ok_or_else(|| format!("unsupported integer expression {expression}").into());
    }
    let literal = expression.trim_end_matches(['u', 'U', 'l', 'L']);
    if let Some(hex) = literal
        .strip_prefix("0x")
        .or_else(|| literal.strip_prefix("0X"))
    {
        return Ok(u32::from_str_radix(hex, 16)?);
    }
    if literal.bytes().all(|byte| byte.is_ascii_digit()) {
        if literal.len() > 1 && literal.starts_with('0') {
            return Ok(u32::from_str_radix(&literal[1..], 8)?);
        }
        return Ok(literal.parse()?);
    }
    Err(format!("unsupported integer expression {expression}").into())
}

fn split_top_level_last_shift(expression: &str) -> Option<(&str, &str, &str)> {
    let mut depth = 0usize;
    let mut split = None;
    let bytes = expression.as_bytes();
    let mut index = 0;
    while index + 1 < bytes.len() {
        match bytes[index] {
            b'(' => depth += 1,
            b')' => depth = depth.checked_sub(1)?,
            _ if depth == 0
                && (expression[index..].starts_with("<<")
                    || expression[index..].starts_with(">>")) =>
            {
                let operator = if expression[index..].starts_with("<<") {
                    "<<"
                } else {
                    ">>"
                };
                split = Some((index, operator));
                index += 1;
            }
            _ => {}
        }
        index += 1;
    }
    let (index, operator) = split?;
    Some((
        expression[..index].trim(),
        operator,
        expression[index + operator.len()..].trim(),
    ))
}

fn strip_outer_parentheses(expression: &str) -> &str {
    let Some(inner) = expression
        .strip_prefix('(')
        .and_then(|inner| inner.strip_suffix(')'))
    else {
        return expression;
    };
    let mut depth = 0usize;
    for (index, byte) in expression.bytes().enumerate() {
        match byte {
            b'(' => depth += 1,
            b')' => {
                let Some(next_depth) = depth.checked_sub(1) else {
                    return expression;
                };
                depth = next_depth;
            }
            _ => {}
        }
        if depth == 0 && index + 1 != expression.len() {
            return expression;
        }
    }
    strip_outer_parentheses(inner.trim())
}

fn split_top_level<'a>(expression: &'a str, operator: &str) -> Option<(&'a str, &'a str)> {
    let mut depth = 0usize;
    let bytes = expression.as_bytes();
    let mut index = 0;
    while index + operator.len() <= bytes.len() {
        match bytes[index] {
            b'(' => depth += 1,
            b')' => depth = depth.checked_sub(1)?,
            _ if depth == 0 && expression[index..].starts_with(operator) => {
                return Some((
                    expression[..index].trim(),
                    expression[index + operator.len()..].trim(),
                ));
            }
            _ => {}
        }
        index += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{parse, strip_comments};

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
        let mut in_block_comment = false;
        assert_eq!(
            strip_comments("OD_A/* separated */B", &mut in_block_comment),
            "OD_A B"
        );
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
}
