//! Structured, zero-dependency C header lexer and recursive-descent parser for
//! pinned OpenDisplay protocol headers (`opendisplay_protocol.h` and `opendisplay_structs.h`).
//!
//! Extracts `#define` numeric/string macros, `enum` declarations, packed `struct`
//! definitions (with exact byte offsets, primitive types, and array lengths),
//! `OD_STATIC_ASSERT(sizeof(struct ...) == N, ...)` size assertions, and
//! Doxygen-style `/** ... */` / `/**< ... */` / `/* @doc "..." */` comments.

use std::{collections::BTreeMap, path::Path};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CDefineValue {
    Integer(u32),
    String(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CDefine {
    pub name: String,
    pub value: CDefineValue,
    pub doc: Option<String>,
    pub line: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CEnumMember {
    pub name: String,
    pub value: u32,
    pub doc: Option<String>,
    pub line: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CEnum {
    pub name: String,
    pub doc: Option<String>,
    pub members: Vec<CEnumMember>,
    pub line: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CPrimitive {
    U8,
    I8,
    U16,
    I16,
    U32,
    I32,
    Char,
}

impl CPrimitive {
    pub fn from_c_name(name: &str) -> Option<Self> {
        match name {
            "uint8_t" => Some(Self::U8),
            "int8_t" => Some(Self::I8),
            "uint16_t" => Some(Self::U16),
            "int16_t" => Some(Self::I16),
            "uint32_t" => Some(Self::U32),
            "int32_t" => Some(Self::I32),
            "char" => Some(Self::Char),
            _ => None,
        }
    }

    pub const fn wire_size(self) -> usize {
        match self {
            Self::U8 | Self::I8 | Self::Char => 1,
            Self::U16 | Self::I16 => 2,
            Self::U32 | Self::I32 => 4,
        }
    }

    pub const fn rust_type(self) -> &'static str {
        match self {
            Self::U8 | Self::Char => "u8",
            Self::I8 => "i8",
            Self::U16 => "u16",
            Self::I16 => "i16",
            Self::U32 => "u32",
            Self::I32 => "i32",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CField {
    pub name: String,
    pub ty: CPrimitive,
    pub array_len: Option<usize>,
    pub offset: usize,
    pub wire_size: usize,
    pub doc: Option<String>,
    pub line: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CStruct {
    pub name: String,
    pub doc: Option<String>,
    pub packed: bool,
    pub fields: Vec<CField>,
    pub wire_size: usize,
    pub line: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CStaticAssertSize {
    pub struct_name: String,
    pub expected_size: usize,
    pub line: usize,
}

#[derive(Clone, Debug, Default)]
pub struct ParsedHeader {
    pub defines: Vec<CDefine>,
    pub enums: Vec<CEnum>,
    pub structs: Vec<CStruct>,
    pub static_asserts: Vec<CStaticAssertSize>,
    pub values: BTreeMap<String, u32>,
    pub strings: BTreeMap<String, String>,
    pub value_docs: BTreeMap<String, String>,
}

/// Options controlling how `#define` macros are filtered and validated.
#[derive(Clone, Copy, Debug)]
pub struct ParseOptions {
    /// If `Some(prefix)`, only macros starting with `prefix` are evaluated as
    /// protocol constants; other `#define`s (like helper/guard macros) are skipped.
    /// If `None`, all `#define`s with a value are evaluated.
    pub macro_prefix: Option<&'static str>,
    /// Name of an include-guard macro allowed to have no value.
    pub allowed_empty_guard: Option<&'static str>,
    /// Whether to reject conditional declarations outside the top-level include guard.
    pub reject_conditionals: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum TokenKind {
    Directive {
        keyword: String,
        rest: String,
        doc: Option<String>,
    },
    DocBefore(String),
    DocAfter(String),
    Ident(String),
    IntLit(String),
    StringLit(String),
    LBrace,
    RBrace,
    LParen,
    RParen,
    LBracket,
    RBracket,
    Semi,
    Comma,
    Eq,
    EqEq,
    Pipe,
    Caret,
    Amp,
    Shl,
    Shr,
    Plus,
    Minus,
    Star,
    Slash,
    Tilde,
}

#[derive(Clone, Debug)]
struct Token {
    kind: TokenKind,
    line: usize,
}

/// Lex a C header into a flat token stream while preserving doc comments and
/// preprocessor directives with exact 1-based line numbers.
fn tokenize(source: &str, path: &Path) -> Result<Vec<Token>, Box<dyn std::error::Error>> {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut line = 1usize;
    let mut line_start = true;
    let mut tokens = Vec::new();

    while i < len {
        let b = bytes[i];
        if b == b'\n' {
            line += 1;
            i += 1;
            line_start = true;
            continue;
        }
        if b == b'\r' || b == b' ' || b == b'\t' {
            i += 1;
            continue;
        }

        // Line comment
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        // Block comment (may be /** ... */ or /**< ... */)
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            let start_line = line;
            let is_doc_after = i + 3 < len && bytes[i + 2] == b'*' && bytes[i + 3] == b'<';
            let is_doc_before = !is_doc_after
                && i + 2 < len
                && bytes[i + 2] == b'*'
                && !(i + 3 < len && bytes[i + 3] == b'/');
            let content_start = if is_doc_after {
                i + 4
            } else if is_doc_before {
                i + 3
            } else {
                i + 2
            };
            i += 2;
            let mut closed = false;
            let mut content_end = i;
            while i + 1 < len {
                if bytes[i] == b'\n' {
                    line += 1;
                }
                if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    content_end = i;
                    i += 2;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err(format!(
                    "{}:{start_line}: unterminated block comment",
                    path.display()
                )
                .into());
            }
            if is_doc_after {
                let raw = &source[content_start..content_end];
                tokens.push(Token {
                    kind: TokenKind::DocAfter(clean_doc_comment(raw)),
                    line: start_line,
                });
            } else if is_doc_before {
                let raw = &source[content_start..content_end];
                tokens.push(Token {
                    kind: TokenKind::DocBefore(clean_doc_comment(raw)),
                    line: start_line,
                });
            }
            continue;
        }

        // Preprocessor directive at start of line
        if b == b'#' && line_start {
            let start_line = line;
            i += 1;
            let mut raw = String::new();
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len && bytes[i + 1] == b'\n' {
                    line += 1;
                    i += 2;
                    raw.push(' ');
                    continue;
                }
                if bytes[i] == b'\n' {
                    break;
                }
                raw.push(bytes[i] as char);
                i += 1;
            }
            let (code, doc) = split_directive_comment(&raw);
            let trimmed = code.trim();
            if !trimmed.is_empty() {
                let (keyword, rest) = match trimmed.split_once(char::is_whitespace) {
                    Some((k, r)) => (k.to_owned(), r.trim().to_owned()),
                    None => (trimmed.to_owned(), String::new()),
                };
                tokens.push(Token {
                    kind: TokenKind::Directive { keyword, rest, doc },
                    line: start_line,
                });
            }
            line_start = false;
            continue;
        }

        line_start = false;

        // String literal
        if b == b'"' {
            let start_line = line;
            i += 1;
            let mut s = String::new();
            let mut closed = false;
            while i < len {
                let c = bytes[i];
                if c == b'\n' {
                    break;
                }
                if c == b'\\' && i + 1 < len {
                    s.push(c as char);
                    s.push(bytes[i + 1] as char);
                    i += 2;
                    continue;
                }
                if c == b'"' {
                    i += 1;
                    closed = true;
                    break;
                }
                s.push(c as char);
                i += 1;
            }
            if !closed {
                return Err(format!(
                    "{}:{start_line}: unterminated string literal",
                    path.display()
                )
                .into());
            }
            tokens.push(Token {
                kind: TokenKind::StringLit(s),
                line: start_line,
            });
            continue;
        }

        // Identifier
        if b == b'_' || b.is_ascii_alphabetic() {
            let start = i;
            while i < len && (bytes[i] == b'_' || bytes[i].is_ascii_alphanumeric()) {
                i += 1;
            }
            tokens.push(Token {
                kind: TokenKind::Ident(source[start..i].to_owned()),
                line,
            });
            continue;
        }

        // Integer literal
        if b.is_ascii_digit() {
            let start = i;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            tokens.push(Token {
                kind: TokenKind::IntLit(source[start..i].to_owned()),
                line,
            });
            continue;
        }

        // Two-character operators
        if i + 1 < len {
            let two = &bytes[i..i + 2];
            let kind = match two {
                b"<<" => Some(TokenKind::Shl),
                b">>" => Some(TokenKind::Shr),
                b"==" => Some(TokenKind::EqEq),
                _ => None,
            };
            if let Some(kind) = kind {
                tokens.push(Token { kind, line });
                i += 2;
                continue;
            }
        }

        // Single-character punctuation
        let kind = match b {
            b'{' => Some(TokenKind::LBrace),
            b'}' => Some(TokenKind::RBrace),
            b'(' => Some(TokenKind::LParen),
            b')' => Some(TokenKind::RParen),
            b'[' => Some(TokenKind::LBracket),
            b']' => Some(TokenKind::RBracket),
            b';' => Some(TokenKind::Semi),
            b',' => Some(TokenKind::Comma),
            b'=' => Some(TokenKind::Eq),
            b'|' => Some(TokenKind::Pipe),
            b'^' => Some(TokenKind::Caret),
            b'&' => Some(TokenKind::Amp),
            b'+' => Some(TokenKind::Plus),
            b'-' => Some(TokenKind::Minus),
            b'*' => Some(TokenKind::Star),
            b'/' => Some(TokenKind::Slash),
            b'~' => Some(TokenKind::Tilde),
            _ => None,
        };
        if let Some(kind) = kind {
            tokens.push(Token { kind, line });
        }
        i += 1;
    }

    Ok(tokens)
}

fn clean_doc_comment(raw: &str) -> String {
    raw.lines()
        .map(|line| line.trim().trim_start_matches('*').trim())
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Split a preprocessor directive line into (code, optional trailing comment text).
fn split_directive_comment(raw: &str) -> (String, Option<String>) {
    let mut code = String::new();
    let mut in_string = false;
    let mut escaped = false;
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if in_string {
            code.push(c as char);
            if escaped {
                escaped = false;
            } else if c == b'\\' {
                escaped = true;
            } else if c == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if c == b'"' {
            in_string = true;
            code.push('"');
            i += 1;
            continue;
        }
        if c == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            let rest = &raw[i + 2..];
            let comment = rest
                .split_once("*/")
                .map_or(rest, |(before, _)| before)
                .trim();
            let doc = (!comment.is_empty()).then(|| clean_doc_comment(comment));
            return (code, doc);
        }
        if c == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            let comment = raw[i + 2..].trim();
            let doc = (!comment.is_empty()).then(|| comment.to_owned());
            return (code, doc);
        }
        code.push(c as char);
        i += 1;
    }
    (code, None)
}

/// Extract `@doc "..."` prose from a Doxygen comment if present.
pub fn extract_doc_tag(comment: &str) -> Option<String> {
    let (_, after) = comment.split_once("@doc")?;
    let trimmed = after.trim_start();
    let rest = trimmed.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = rest.chars();
    let mut escaped = false;
    for c in chars.by_ref() {
        if escaped {
            out.push(c);
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == '"' {
            return Some(out);
        } else {
            out.push(c);
        }
    }
    None
}

/// Parse a C header into structured AST items (`#define`, `enum`, `struct`,
/// `OD_STATIC_ASSERT`) with strict validation.
pub fn parse_header(
    source: &str,
    path: &Path,
    options: ParseOptions,
) -> Result<ParsedHeader, Box<dyn std::error::Error>> {
    let tokens = tokenize(source, path)?;
    let mut parser = Parser {
        tokens: &tokens,
        pos: 0,
        path,
        options,
        out: ParsedHeader::default(),
        conditional_depth: 0,
        first_directive_seen: false,
        include_guard_candidate: None,
        has_include_guard: false,
    };
    parser.parse_translation_unit()?;
    parser.verify_static_asserts()?;
    Ok(parser.out)
}

struct Parser<'a> {
    tokens: &'a [Token],
    pos: usize,
    path: &'a Path,
    options: ParseOptions,
    out: ParsedHeader,
    conditional_depth: usize,
    first_directive_seen: bool,
    include_guard_candidate: Option<String>,
    has_include_guard: bool,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<&'a Token> {
        self.tokens.get(self.pos)
    }

    fn next(&mut self) -> Option<&'a Token> {
        let tok = self.tokens.get(self.pos)?;
        self.pos += 1;
        Some(tok)
    }

    fn is_conditional(&self) -> bool {
        self.conditional_depth > 0 && !(self.conditional_depth == 1 && self.has_include_guard)
    }

    fn parse_translation_unit(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        let mut pending_doc: Option<String> = None;

        while let Some(tok) = self.peek() {
            match &tok.kind {
                TokenKind::DocBefore(doc) => {
                    pending_doc = Some(doc.clone());
                    self.pos += 1;
                }
                TokenKind::DocAfter(_) => {
                    self.pos += 1;
                }
                TokenKind::Directive { keyword, rest, doc } => {
                    let line = tok.line;
                    let keyword = keyword.clone();
                    let rest = rest.clone();
                    let doc = doc.clone();
                    self.pos += 1;
                    pending_doc = None;
                    self.handle_directive(&keyword, &rest, doc, line)?;
                }
                TokenKind::Ident(ident) if ident == "enum" => {
                    let doc = pending_doc.take();
                    self.parse_enum(doc)?;
                }
                TokenKind::Ident(ident) if ident == "struct" => {
                    let doc = pending_doc.take();
                    self.parse_struct(doc)?;
                }
                TokenKind::Ident(ident) if ident == "OD_STATIC_ASSERT" => {
                    pending_doc = None;
                    self.parse_static_assert()?;
                }
                _ => {
                    pending_doc = None;
                    self.pos += 1;
                }
            }
        }
        Ok(())
    }

    fn handle_directive(
        &mut self,
        keyword: &str,
        rest: &str,
        doc: Option<String>,
        line: usize,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let first_arg = rest.split_whitespace().next().unwrap_or_default();
        match keyword {
            "if" | "ifdef" => {
                self.first_directive_seen = true;
                self.conditional_depth += 1;
                return Ok(());
            }
            "ifndef" => {
                if !self.first_directive_seen && self.conditional_depth == 0 {
                    self.include_guard_candidate = Some(first_arg.to_owned());
                }
                self.first_directive_seen = true;
                self.conditional_depth += 1;
                return Ok(());
            }
            "endif" => {
                self.conditional_depth = self.conditional_depth.saturating_sub(1);
                if self.conditional_depth == 0 {
                    self.include_guard_candidate = None;
                    self.has_include_guard = false;
                }
                return Ok(());
            }
            "else" | "elif" => {
                if self.conditional_depth == 1 {
                    self.include_guard_candidate = None;
                    self.has_include_guard = false;
                }
                return Ok(());
            }
            "define" => {
                self.first_directive_seen = true;
                if self.conditional_depth == 1
                    && self.include_guard_candidate.as_deref() == Some(first_arg)
                {
                    self.has_include_guard = true;
                }
            }
            _ => {
                self.first_directive_seen = true;
                return Ok(());
            }
        }

        let Some((name, expr_str)) = rest.split_once(char::is_whitespace) else {
            let name = rest.trim();
            if self.options.allowed_empty_guard == Some(name) {
                return Ok(());
            }
            if let Some(prefix) = self.options.macro_prefix {
                if name.starts_with(prefix) {
                    return Err(format!(
                        "{}:{line}: missing value for {name}",
                        self.path.display()
                    )
                    .into());
                }
                return Ok(());
            }
            return Err(format!("{}:{line}: missing value for {name}", self.path.display()).into());
        };

        if name.contains('(') {
            return Ok(());
        }
        if let Some(prefix) = self.options.macro_prefix {
            if !name.starts_with(prefix) {
                return Ok(());
            }
        }
        if !is_valid_c_ident(name) {
            return Err(format!(
                "{}:{line}: unsupported macro name {name}",
                self.path.display()
            )
            .into());
        }
        if self.options.reject_conditionals && self.is_conditional() {
            return Err(format!(
                "{}:{line}: conditional protocol constants are unsupported",
                self.path.display()
            )
            .into());
        }

        let expr_str = expr_str.trim();
        let extracted_doc = doc.as_deref().and_then(extract_doc_tag);

        if expr_str.starts_with('"') {
            let string = expr_str
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .filter(|v| !v.contains(['\\', '"']))
                .ok_or_else(|| {
                    format!(
                        "{}:{line}: unsupported string for {name}",
                        self.path.display()
                    )
                })?;
            if self.out.values.contains_key(name)
                || self
                    .out
                    .strings
                    .insert(name.to_owned(), string.to_owned())
                    .is_some()
            {
                return Err(format!("{}:{line}: duplicate {name}", self.path.display()).into());
            }
            self.out.defines.push(CDefine {
                name: name.to_owned(),
                value: CDefineValue::String(string.to_owned()),
                doc: extracted_doc,
                line,
            });
            return Ok(());
        }

        let value = eval_c_expr_str(expr_str, &self.out.values, self.path, line)
            .map_err(|e| format!("{}:{line}: {name}: {e}", self.path.display()))?;
        if self.out.strings.contains_key(name)
            || self.out.values.insert(name.to_owned(), value).is_some()
        {
            return Err(format!("{}:{line}: duplicate {name}", self.path.display()).into());
        }
        if let Some(ref d) = extracted_doc {
            self.out.value_docs.insert(name.to_owned(), d.clone());
        }
        self.out.defines.push(CDefine {
            name: name.to_owned(),
            value: CDefineValue::Integer(value),
            doc: extracted_doc,
            line,
        });
        Ok(())
    }

    fn parse_enum(&mut self, doc: Option<String>) -> Result<(), Box<dyn std::error::Error>> {
        let enum_tok = self.next().expect("enum keyword");
        let start_line = enum_tok.line;
        if self.options.reject_conditionals && self.is_conditional() {
            return Err(format!(
                "{}:{start_line}: conditional enum declarations are unsupported",
                self.path.display()
            )
            .into());
        }
        let name = match self.next() {
            Some(Token {
                kind: TokenKind::Ident(name),
                ..
            }) => name.clone(),
            _ => {
                return Err(format!(
                    "{}:{start_line}: unsupported enum declaration",
                    self.path.display()
                )
                .into());
            }
        };
        match self.next() {
            Some(Token {
                kind: TokenKind::LBrace,
                ..
            }) => {}
            _ => {
                return Err(format!(
                    "{}:{start_line}: expected '{{' after enum {name}",
                    self.path.display()
                )
                .into());
            }
        }

        let mut members = Vec::new();
        let mut next_value = 0u32;

        loop {
            let Some(tok) = self.peek() else {
                return Err(format!("{}: unterminated enum {name}", self.path.display()).into());
            };
            match &tok.kind {
                TokenKind::RBrace => {
                    self.pos += 1;
                    if matches!(self.peek().map(|t| &t.kind), Some(TokenKind::Semi)) {
                        self.pos += 1;
                    }
                    break;
                }
                TokenKind::Directive { keyword, rest, doc } => {
                    let line = tok.line;
                    let keyword = keyword.clone();
                    let rest = rest.clone();
                    let doc = doc.clone();
                    self.pos += 1;
                    self.handle_directive(&keyword, &rest, doc, line)?;
                    continue;
                }
                TokenKind::DocBefore(_) | TokenKind::DocAfter(_) => {
                    self.pos += 1;
                    continue;
                }
                TokenKind::Ident(member_name) => {
                    let member_line = tok.line;
                    if self.options.reject_conditionals && self.is_conditional() {
                        return Err(format!(
                            "{}:{member_line}: conditional enum members are unsupported",
                            self.path.display()
                        )
                        .into());
                    }
                    let member_name = member_name.clone();
                    self.pos += 1;

                    let value = if matches!(self.peek().map(|t| &t.kind), Some(TokenKind::Eq)) {
                        self.pos += 1;
                        self.parse_expr().map_err(|e| {
                            format!("{}:{member_line}: {name}: {e}", self.path.display())
                        })?
                    } else {
                        next_value
                    };

                    if matches!(self.peek().map(|t| &t.kind), Some(TokenKind::Comma)) {
                        self.pos += 1;
                    }

                    let member_doc = if let Some(Token {
                        kind: TokenKind::DocAfter(d),
                        ..
                    }) = self.peek()
                    {
                        let d = d.clone();
                        self.pos += 1;
                        extract_doc_tag(&d).or(Some(d))
                    } else {
                        None
                    };

                    if self.out.values.insert(member_name.clone(), value).is_some() {
                        return Err(format!(
                            "{}:{member_line}: duplicate {member_name}",
                            self.path.display()
                        )
                        .into());
                    }
                    if let Some(ref d) = member_doc {
                        self.out.value_docs.insert(member_name.clone(), d.clone());
                    }
                    members.push(CEnumMember {
                        name: member_name,
                        value,
                        doc: member_doc,
                        line: member_line,
                    });
                    next_value = value.checked_add(1).ok_or_else(|| {
                        format!("{}:{member_line}: enum overflow", self.path.display())
                    })?;
                }
                _ => {
                    return Err(format!(
                        "{}:{}: unexpected token in enum {name}",
                        self.path.display(),
                        tok.line
                    )
                    .into());
                }
            }
        }

        self.out.enums.push(CEnum {
            name,
            doc,
            members,
            line: start_line,
        });
        Ok(())
    }

    fn parse_struct(&mut self, doc: Option<String>) -> Result<(), Box<dyn std::error::Error>> {
        let struct_tok = self.next().expect("struct keyword");
        let start_line = struct_tok.line;
        let Some(Token {
            kind: TokenKind::Ident(name),
            ..
        }) = self.peek()
        else {
            return Ok(());
        };
        let name = name.clone();
        self.pos += 1;

        // Forward declaration or `sizeof(struct Foo)` reference — only parse body if `{` follows.
        if !matches!(self.peek().map(|t| &t.kind), Some(TokenKind::LBrace)) {
            return Ok(());
        }
        self.pos += 1; // consume `{`

        let mut fields = Vec::new();
        let mut offset = 0usize;

        loop {
            let Some(tok) = self.peek() else {
                return Err(format!("{}: unterminated struct {name}", self.path.display()).into());
            };
            match &tok.kind {
                TokenKind::RBrace => {
                    self.pos += 1;
                    break;
                }
                TokenKind::DocBefore(_) | TokenKind::DocAfter(_) => {
                    self.pos += 1;
                    continue;
                }
                TokenKind::Ident(ty_name) => {
                    let field_line = tok.line;
                    let ty_name = ty_name.clone();
                    self.pos += 1;

                    let Some(prim) = CPrimitive::from_c_name(&ty_name) else {
                        return Err(format!(
                            "{}:{field_line}: unsupported field type {ty_name} in struct {name}",
                            self.path.display()
                        )
                        .into());
                    };
                    let Some(Token {
                        kind: TokenKind::Ident(field_name),
                        ..
                    }) = self.next()
                    else {
                        return Err(format!(
                            "{}:{field_line}: expected field name in struct {name}",
                            self.path.display()
                        )
                        .into());
                    };
                    let field_name = field_name.clone();

                    let array_len =
                        if matches!(self.peek().map(|t| &t.kind), Some(TokenKind::LBracket)) {
                            self.pos += 1;
                            let len = self.parse_expr().map_err(|e| {
                                format!(
                                "{}:{field_line}: invalid array length in {name}.{field_name}: {e}",
                                self.path.display()
                            )
                            })? as usize;
                            if !matches!(self.next().map(|t| &t.kind), Some(TokenKind::RBracket)) {
                                return Err(format!(
                                    "{}:{field_line}: expected ']' in {name}.{field_name}",
                                    self.path.display()
                                )
                                .into());
                            }
                            Some(len)
                        } else {
                            None
                        };

                    if !matches!(self.next().map(|t| &t.kind), Some(TokenKind::Semi)) {
                        return Err(format!(
                            "{}:{field_line}: expected ';' after {name}.{field_name}",
                            self.path.display()
                        )
                        .into());
                    }

                    let field_doc = if let Some(Token {
                        kind: TokenKind::DocAfter(d),
                        ..
                    }) = self.peek()
                    {
                        let d = d.clone();
                        self.pos += 1;
                        Some(d)
                    } else {
                        None
                    };

                    let wire_size = prim.wire_size() * array_len.unwrap_or(1);
                    fields.push(CField {
                        name: field_name,
                        ty: prim,
                        array_len,
                        offset,
                        wire_size,
                        doc: field_doc,
                        line: field_line,
                    });
                    offset += wire_size;
                }
                _ => {
                    return Err(format!(
                        "{}:{}: unexpected token in struct {name}",
                        self.path.display(),
                        tok.line
                    )
                    .into());
                }
            }
        }

        // Check for optional `__attribute__((packed))` before `;`
        let mut packed = false;
        while let Some(tok) = self.peek() {
            match &tok.kind {
                TokenKind::Semi => {
                    self.pos += 1;
                    break;
                }
                TokenKind::Ident(id) if id == "packed" => {
                    packed = true;
                    self.pos += 1;
                }
                _ => {
                    self.pos += 1;
                }
            }
        }

        self.out.structs.push(CStruct {
            name,
            doc,
            packed,
            fields,
            wire_size: offset,
            line: start_line,
        });
        Ok(())
    }

    fn parse_static_assert(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        let tok = self.next().expect("OD_STATIC_ASSERT");
        let line = tok.line;
        if !matches!(self.next().map(|t| &t.kind), Some(TokenKind::LParen)) {
            return Ok(());
        }
        // Match `sizeof(struct Name) == N`
        if matches!(self.peek().map(|t| &t.kind), Some(TokenKind::Ident(s)) if s == "sizeof") {
            self.pos += 1;
            if matches!(self.peek().map(|t| &t.kind), Some(TokenKind::LParen)) {
                self.pos += 1;
                if matches!(self.peek().map(|t| &t.kind), Some(TokenKind::Ident(s)) if s == "struct")
                {
                    self.pos += 1;
                }
                if let Some(Token {
                    kind: TokenKind::Ident(struct_name),
                    ..
                }) = self.peek()
                {
                    let struct_name = struct_name.clone();
                    self.pos += 1;
                    if matches!(self.peek().map(|t| &t.kind), Some(TokenKind::RParen)) {
                        self.pos += 1;
                        if matches!(self.peek().map(|t| &t.kind), Some(TokenKind::EqEq)) {
                            self.pos += 1;
                            if let Ok(expected_size) = self.parse_expr() {
                                self.out.static_asserts.push(CStaticAssertSize {
                                    struct_name,
                                    expected_size: expected_size as usize,
                                    line,
                                });
                            }
                        }
                    }
                }
            }
        }
        // Consume until `;`
        while let Some(t) = self.next() {
            if matches!(t.kind, TokenKind::Semi) {
                break;
            }
        }
        Ok(())
    }

    fn verify_static_asserts(&self) -> Result<(), Box<dyn std::error::Error>> {
        let sizes: BTreeMap<&str, usize> = self
            .out
            .structs
            .iter()
            .map(|s| (s.name.as_str(), s.wire_size))
            .collect();
        for check in &self.out.static_asserts {
            if let Some(&actual) = sizes.get(check.struct_name.as_str()) {
                if actual != check.expected_size {
                    return Err(format!(
                        "{}:{}: OD_STATIC_ASSERT mismatch for struct {}: computed {} bytes, expected {} bytes",
                        self.path.display(),
                        check.line,
                        check.struct_name,
                        actual,
                        check.expected_size
                    )
                    .into());
                }
            }
        }
        Ok(())
    }

    // Recursive-descent constant expression parser:
    // expr       := bit_or
    // bit_or     := bit_xor ('|' bit_xor)*
    // bit_xor    := bit_and ('^' bit_and)*
    // bit_and    := shift   ('&' shift)*
    // shift      := add     (('<<' | '>>') add)*
    // add        := primary (('+' | '-') primary)*
    // primary    := INT | IDENT | '(' expr ')'
    fn parse_expr(&mut self) -> Result<u32, String> {
        self.parse_bit_or()
    }

    fn parse_bit_or(&mut self) -> Result<u32, String> {
        let mut lhs = self.parse_bit_xor()?;
        while matches!(self.peek().map(|t| &t.kind), Some(TokenKind::Pipe)) {
            self.pos += 1;
            let rhs = self.parse_bit_xor()?;
            lhs |= rhs;
        }
        Ok(lhs)
    }

    fn parse_bit_xor(&mut self) -> Result<u32, String> {
        let mut lhs = self.parse_bit_and()?;
        while matches!(self.peek().map(|t| &t.kind), Some(TokenKind::Caret)) {
            self.pos += 1;
            let rhs = self.parse_bit_and()?;
            lhs ^= rhs;
        }
        Ok(lhs)
    }

    fn parse_bit_and(&mut self) -> Result<u32, String> {
        let mut lhs = self.parse_shift()?;
        while matches!(self.peek().map(|t| &t.kind), Some(TokenKind::Amp)) {
            self.pos += 1;
            let rhs = self.parse_shift()?;
            lhs &= rhs;
        }
        Ok(lhs)
    }

    fn parse_shift(&mut self) -> Result<u32, String> {
        let mut lhs = self.parse_primary()?;
        while let Some(op) = self.peek().and_then(|t| match t.kind {
            TokenKind::Shl => Some("<<"),
            TokenKind::Shr => Some(">>"),
            _ => None,
        }) {
            self.pos += 1;
            let rhs = self.parse_primary()?;
            lhs = match op {
                "<<" => {
                    let shifted = lhs
                        .checked_shl(rhs)
                        .ok_or_else(|| format!("invalid shift {lhs} << {rhs}"))?;
                    if (shifted >> rhs) != lhs {
                        return Err(format!("shift overflows: {lhs} << {rhs}"));
                    }
                    shifted
                }
                ">>" => lhs
                    .checked_shr(rhs)
                    .ok_or_else(|| format!("invalid shift {lhs} >> {rhs}"))?,
                _ => unreachable!(),
            };
        }
        Ok(lhs)
    }

    fn parse_primary(&mut self) -> Result<u32, String> {
        let Some(tok) = self.next() else {
            return Err("unexpected end of expression".to_owned());
        };
        match &tok.kind {
            TokenKind::IntLit(raw) => parse_c_integer_literal(raw)
                .ok_or_else(|| format!("unsupported integer literal {raw}")),
            TokenKind::Ident(ident) => self
                .out
                .values
                .get(ident)
                .copied()
                .ok_or_else(|| format!("unsupported integer expression {ident}")),
            TokenKind::LParen => {
                let val = self.parse_expr()?;
                if !matches!(self.next().map(|t| &t.kind), Some(TokenKind::RParen)) {
                    return Err("expected ')'".to_owned());
                }
                Ok(val)
            }
            other => Err(format!("unexpected token {other:?} in expression")),
        }
    }
}

pub fn eval_c_expr_str(
    expr_str: &str,
    known_values: &BTreeMap<String, u32>,
    path: &Path,
    line: usize,
) -> Result<u32, String> {
    let tokens = tokenize(expr_str, path).map_err(|e| e.to_string())?;
    let mut parser = Parser {
        tokens: &tokens,
        pos: 0,
        path,
        options: ParseOptions {
            macro_prefix: None,
            allowed_empty_guard: None,
            reject_conditionals: false,
        },
        out: ParsedHeader {
            values: known_values.clone(),
            ..Default::default()
        },
        conditional_depth: 0,
        first_directive_seen: false,
        include_guard_candidate: None,
        has_include_guard: false,
    };
    let val = parser.parse_expr()?;
    if parser.pos != tokens.len() {
        return Err(format!(
            "unsupported trailing tokens in expression at line {line}: {expr_str}"
        ));
    }
    Ok(val)
}

pub fn parse_c_integer_literal(raw: &str) -> Option<u32> {
    let literal = raw.trim_end_matches(['u', 'U', 'l', 'L']);
    if let Some(hex) = literal
        .strip_prefix("0x")
        .or_else(|| literal.strip_prefix("0X"))
    {
        u32::from_str_radix(hex, 16).ok()
    } else if literal.bytes().all(|byte| byte.is_ascii_digit()) {
        if literal.len() > 1 && literal.starts_with('0') {
            u32::from_str_radix(&literal[1..], 8).ok()
        } else {
            literal.parse().ok()
        }
    } else {
        None
    }
}

fn is_valid_c_ident(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .enumerate()
            .all(|(i, b)| b == b'_' || b.is_ascii_alphabetic() || (i > 0 && b.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{parse_c_integer_literal, parse_header, CPrimitive, ParseOptions};

    #[test]
    fn parses_packed_structs_with_offsets_and_static_assert() {
        let source = r#"
#ifndef TEST_H
#define TEST_H

/** @enum DemoState @doc "Demo state enum." */
enum DemoState {
    OD_DEMO_OFF = 0x00, /**< @doc "off" */
    OD_DEMO_ON  = 0x01, /**< @doc "on" */
};

/** @struct DemoMsg @message CMD_DEMO @endian le @doc "Demo message." */
struct DemoMsg {
    uint8_t  state;   /**< @enum DemoState @doc "current state" */
    uint16_t count;   /**< @endian le @doc "item count" */
    uint8_t  tag[4];  /**< @doc "tag bytes" */
    int32_t  delta;   /**< @endian le @doc "signed delta" */
} __attribute__((packed));
OD_STATIC_ASSERT(sizeof(struct DemoMsg) == 11, "DemoMsg wire size");

#endif
"#;
        let parsed = parse_header(
            source,
            Path::new("demo.h"),
            ParseOptions {
                macro_prefix: Some("OD_"),
                allowed_empty_guard: None,
                reject_conditionals: true,
            },
        )
        .unwrap();

        assert_eq!(parsed.enums.len(), 1);
        assert_eq!(parsed.enums[0].members.len(), 2);
        assert_eq!(parsed.enums[0].members[0].doc.as_deref(), Some("off"));

        assert_eq!(parsed.structs.len(), 1);
        let s = &parsed.structs[0];
        assert_eq!(s.name, "DemoMsg");
        assert!(s.packed);
        assert_eq!(s.wire_size, 11);
        assert_eq!(s.fields.len(), 4);
        assert_eq!(s.fields[0].offset, 0);
        assert_eq!(s.fields[1].offset, 1);
        assert_eq!(s.fields[1].ty, CPrimitive::U16);
        assert_eq!(s.fields[2].offset, 3);
        assert_eq!(s.fields[2].array_len, Some(4));
        assert_eq!(s.fields[3].offset, 7);
        assert_eq!(s.fields[3].ty, CPrimitive::I32);
    }

    #[test]
    fn rejects_mismatched_static_assert() {
        let source = r#"
struct BadSize {
    uint8_t a;
    uint16_t b;
} __attribute__((packed));
OD_STATIC_ASSERT(sizeof(struct BadSize) == 4, "wrong size");
"#;
        let err = parse_header(
            source,
            Path::new("bad.h"),
            ParseOptions {
                macro_prefix: Some("OD_"),
                allowed_empty_guard: None,
                reject_conditionals: true,
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("OD_STATIC_ASSERT mismatch"));
    }

    #[test]
    fn parses_integer_literals_within_u32() {
        assert_eq!(parse_c_integer_literal("0xffffffffu"), Some(u32::MAX));
        assert_eq!(parse_c_integer_literal("010u"), Some(8));
        assert_eq!(parse_c_integer_literal("0x100000000u"), None);
    }
}
