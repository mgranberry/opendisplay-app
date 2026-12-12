//! Subprocess differential shadow comparing Rust `od-proto` transcripts against Python.

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShadowCase<'a> {
    pub op: &'a str,
    pub arg_bytes: &'a [u8],
    pub rust_bytes: &'a [u8],
    /// Frame byte lengths in transcript order; empty means a single frame.
    pub rust_frame_lengths: &'a [usize],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShadowComparison {
    pub op: String,
    pub rust_hex: String,
    pub python_hex: String,
    pub matched: bool,
    pub first_difference: Option<usize>,
}

#[derive(Debug)]
pub enum ShadowError {
    Io(std::io::Error),
    UnexpectedEof,
    BadStatus,
    MissingReferencePath,
    InvalidResponse { op: String, detail: String },
}

impl From<std::io::Error> for ShadowError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

pub fn to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write;
        let _ = write!(out, "{b:02x}");
    }
    out
}

pub fn first_difference(left: &[u8], right: &[u8]) -> Option<usize> {
    let shared_len = left.len().min(right.len());
    left.iter()
        .zip(right)
        .position(|(a, b)| a != b)
        .or_else(|| (left.len() != right.len()).then_some(shared_len))
}

fn first_frame_difference(left: &[Vec<u8>], right: &[Vec<u8>]) -> Option<usize> {
    let mut byte_offset = 0usize;
    for (left_frame, right_frame) in left.iter().zip(right) {
        if let Some(offset) = first_difference(left_frame, right_frame) {
            return Some(byte_offset + offset);
        }
        byte_offset += left_frame.len();
    }
    (left.len() != right.len()).then_some(byte_offset)
}

fn json_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for character in value.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                use std::fmt::Write;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Runs `python_cmd script_path` over stdio and compares each case's wire bytes.
pub fn run_stdio_shadow(
    python_cmd: &str,
    script_path: &str,
    cases: &[ShadowCase<'_>],
) -> Result<Vec<ShadowComparison>, ShadowError> {
    let reference_root =
        std::env::var("PY_OPENDISPLAY_ROOT").map_err(|_| ShadowError::MissingReferencePath)?;
    let mut child = Command::new(python_cmd)
        .arg(script_path)
        .env("PY_OPENDISPLAY_ROOT", reference_root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;

    let mut stdin = child.stdin.take().ok_or(ShadowError::UnexpectedEof)?;
    let stdout = child.stdout.take().ok_or(ShadowError::UnexpectedEof)?;
    let mut reader = BufReader::new(stdout);

    let mut results = Vec::with_capacity(cases.len());
    for case in cases {
        let arg_hex = to_hex(case.arg_bytes);
        writeln!(
            stdin,
            "{{\"op\":{},\"arg\":{}}}",
            json_string(case.op),
            json_string(&arg_hex)
        )?;
        stdin.flush()?;

        let mut line = String::new();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            return Err(ShadowError::UnexpectedEof);
        }
        let python_hex = line.trim().to_owned();
        let python_frames = python_hex
            .split(',')
            .map(|frame| {
                decode_hex(frame).ok_or_else(|| ShadowError::InvalidResponse {
                    op: case.op.to_owned(),
                    detail: format!("invalid hex frame {frame:?}"),
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let rust_frames =
            split_frames(case.rust_bytes, case.rust_frame_lengths).ok_or_else(|| {
                ShadowError::InvalidResponse {
                    op: case.op.to_owned(),
                    detail: "Rust frame lengths do not cover its transcript".to_owned(),
                }
            })?;
        let matched = python_frames == rust_frames;
        let rust_hex = rust_frames
            .iter()
            .map(|frame| to_hex(frame))
            .collect::<Vec<_>>()
            .join(",");
        results.push(ShadowComparison {
            op: case.op.to_owned(),
            rust_hex,
            python_hex,
            matched,
            first_difference: first_frame_difference(&rust_frames, &python_frames),
        });
    }
    drop(stdin);
    let status = child.wait()?;
    if !status.success() {
        return Err(ShadowError::BadStatus);
    }
    Ok(results)
}

fn split_frames(bytes: &[u8], lengths: &[usize]) -> Option<Vec<Vec<u8>>> {
    if lengths.is_empty() {
        return Some(vec![bytes.to_vec()]);
    }
    let mut offset = 0usize;
    let mut frames = Vec::with_capacity(lengths.len());
    for &length in lengths {
        let end = offset.checked_add(length)?;
        frames.push(bytes.get(offset..end)?.to_vec());
        offset = end;
    }
    (offset == bytes.len()).then_some(frames)
}

fn decode_hex(hex: &str) -> Option<Vec<u8>> {
    let (pairs, trailing_byte) = hex.as_bytes().as_chunks::<2>();
    if !trailing_byte.is_empty() {
        return None;
    }
    pairs
        .iter()
        .map(|pair| {
            let digit = |byte: u8| match byte {
                b'0'..=b'9' => Some(byte - b'0'),
                b'a'..=b'f' => Some(byte - b'a' + 10),
                b'A'..=b'F' => Some(byte - b'A' + 10),
                _ => None,
            };
            Some(digit(pair[0])? * 16 + digit(pair[1])?)
        })
        .collect()
}
