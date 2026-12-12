//! Subprocess differential oracle comparing Rust `od-proto` transcripts against Python.

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OracleCase<'a> {
    pub op: &'a str,
    pub arg_bytes: &'a [u8],
    pub rust_bytes: &'a [u8],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OracleComparison {
    pub op: String,
    pub rust_hex: String,
    pub python_hex: String,
    pub matched: bool,
}

#[derive(Debug)]
pub enum OracleError {
    Io(std::io::Error),
    UnexpectedEof,
    BadStatus,
}

impl From<std::io::Error> for OracleError {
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

/// Runs `python_cmd script_path` over stdio and compares each case's wire bytes.
pub fn run_stdio_oracle(
    python_cmd: &str,
    script_path: &str,
    cases: &[OracleCase<'_>],
) -> Result<Vec<OracleComparison>, OracleError> {
    let mut child = Command::new(python_cmd)
        .arg(script_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;

    let mut stdin = child.stdin.take().ok_or(OracleError::UnexpectedEof)?;
    let stdout = child.stdout.take().ok_or(OracleError::UnexpectedEof)?;
    let mut reader = BufReader::new(stdout);

    let mut results = Vec::with_capacity(cases.len());
    for case in cases {
        let arg_hex = to_hex(case.arg_bytes);
        writeln!(stdin, "{} {}", case.op, arg_hex)?;
        stdin.flush()?;

        let mut line = String::new();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            return Err(OracleError::UnexpectedEof);
        }
        let python_hex = line.trim().to_owned();
        let rust_hex = to_hex(case.rust_bytes);
        let matched = python_hex == rust_hex;
        results.push(OracleComparison {
            op: case.op.to_owned(),
            rust_hex,
            python_hex,
            matched,
        });
    }
    drop(stdin);
    let status = child.wait()?;
    if !status.success() {
        return Err(OracleError::BadStatus);
    }
    Ok(results)
}
