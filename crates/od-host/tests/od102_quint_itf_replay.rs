//! OD-102: Replay Quint ITF traces (`specs/connections.qnt`) directly against
//! the real `od_device` multi-connection state machines:
//! - `od_device::SharedDevice<6>` (wrapping `DeviceCore<6>` + `TransferMux`)
//! - `od_device::security::ConnectionSecurity` + `od_crypto_rust::handshake::V1AuthClient`
//!
//! Generates (and caches by spec SHA-256 digest under `target/od102-itf/` or
//! `OD102_ITF_CACHE_DIR`) using a local `quint` binary on `PATH` or pinned
//! `@informalsystems/quint@0.35.0` via `npx`:
//! 1. All 6 named observation witnesses (`CompetingStart`, `StaleDiscard`,
//!    `TakeoverAfterDisconnect`, `InterruptedUpload`, `BothClientsSuccess`,
//!    `AuthDenied`).
//! 2. 250 seeded simulation traces (`seed = 42`, `--max-steps=40`, `--n-traces=250`).
//!
//! Offline / CI behavior:
//! - If valid pre-cached traces exist under `OD102_ITF_CACHE_DIR` (or `target/od102-itf/`),
//!   they are replayed directly with zero external process calls.
//! - Otherwise, a local `quint` binary is preferred over `npx` so offline environments with
//!   Quint installed work without npm access.
//! - If neither pre-cached traces nor a runnable Quint binary is available, the tests skip
//!   cleanly with a diagnostic note unless `OD_REQUIRE_QUINT=1` or `OD102_REQUIRE_QUINT=1`
//!   is set.

use core::future::Future;
use core::pin::pin;
use core::task::{Context, Poll, Waker};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use od_crypto_rust::handshake::{V1AuthClient, V1SessionState};
use od_crypto_rust::{RandomSource, RustCryptoBackend};
use od_device::control::{BoardCrypto, DeviceControl, DeviceIdentConfig};
use od_device::security::{
    ConnectionIngress, ConnectionSecurity, DeviceSecurityConfig, ReplyProtection,
};
use od_device::{DeviceError, DisplayConfiguration, SharedDevice};
use od_proto::crypto::KeySlot;
use od_proto::generated::wire_constants as wire;
use od_proto::identity::FirmwareTarget;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const QUINT_PKG: &str = "@informalsystems/quint@0.35.0";
const SEED: u64 = 42;
const MAX_STEPS: usize = 40;
const EXPECTED_TRACE_COUNT: usize = 250;

const PEER_A: u8 = 1;
const PEER_B: u8 = 2;

const INIT_IMG: u8 = 9;
const IMG_A: u8 = 1;
const IMG_B: u8 = 2;

const DISPLAY_6B: DisplayConfiguration = DisplayConfiguration {
    width: 9,
    height: 3,
    color_scheme: wire::ColorScheme::Mono as u8,
    supports_partial: false,
};

const INITIAL_COMMITTED: [u8; 6] = [9, 8, 7, 6, 5, 4];
const PAYLOAD_A: [u8; 6] = [1, 2, 3, 4, 5, 6];
const PAYLOAD_B: [u8; 6] = [11, 12, 13, 14, 15, 16];
const MASTER_KEY: [u8; 16] = [
    0xA7, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF,
];
const AUTH_TIMEOUT_S: u16 = 3600;
const TICK_STEP_MS: u64 = 30_000;

const OBSERVATIONS: [&str; 6] = [
    "CompetingStart",
    "StaleDiscard",
    "TakeoverAfterDisconnect",
    "InterruptedUpload",
    "BothClientsSuccess",
    "AuthDenied",
];

/// Rare multi-stage observations whose shortest witnesses are extracted
/// deterministically via TLC (`quint verify --backend=tlc --observation=...`)
/// rather than uniform random simulation.
fn uses_tlc_witness(observation: &str) -> bool {
    matches!(
        observation,
        "TakeoverAfterDisconnect" | "BothClientsSuccess"
    )
}

// ---- ITF JSON & TLC trace parsing ----

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ModelMessage {
    peer: u8,
    generation: u32,
    kind: String,
    payload: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ModelState {
    index: usize,
    conn_a: bool,
    conn_b: bool,
    gen_a: u32,
    gen_b: u32,
    auth_a: bool,
    auth_b: bool,
    next_gen: u32,
    phase: String,
    owner_peer: u8,
    owner_gen: u32,
    active_grants: i64,
    staged: u8,
    committed: u8,
    clock: i64,
    deadline: i64,
    pending: BTreeSet<ModelMessage>,
    last_discarded: ModelMessage,
    had_disconnect_abort: bool,
    completed_a: bool,
    completed_b: bool,
    foreign_violation: bool,
    retired_violation: bool,
    auth_violation: bool,
    commit_violation: bool,
    event: String,
}

impl ModelState {
    fn cur_gen(&self, peer: u8) -> u32 {
        match peer {
            PEER_A => self.gen_a,
            PEER_B => self.gen_b,
            _ => 0,
        }
    }

    fn is_stutter_of(&self, other: &Self) -> bool {
        self.conn_a == other.conn_a
            && self.conn_b == other.conn_b
            && self.gen_a == other.gen_a
            && self.gen_b == other.gen_b
            && self.auth_a == other.auth_a
            && self.auth_b == other.auth_b
            && self.next_gen == other.next_gen
            && self.phase == other.phase
            && self.owner_peer == other.owner_peer
            && self.owner_gen == other.owner_gen
            && self.active_grants == other.active_grants
            && self.staged == other.staged
            && self.committed == other.committed
            && self.clock == other.clock
            && self.deadline == other.deadline
            && self.pending == other.pending
            && self.last_discarded == other.last_discarded
            && self.had_disconnect_abort == other.had_disconnect_abort
            && self.completed_a == other.completed_a
            && self.completed_b == other.completed_b
            && self.foreign_violation == other.foreign_violation
            && self.retired_violation == other.retired_violation
            && self.auth_violation == other.auth_violation
            && self.commit_violation == other.commit_violation
            && self.event == other.event
    }

    fn matches_observation(&self, obs: &str) -> bool {
        match obs {
            "CompetingStart" => self.event == "busy",
            "StaleDiscard" => {
                self.event == "stale_discard"
                    && self.last_discarded.generation != 0
                    && self.last_discarded.generation != self.cur_gen(self.last_discarded.peer)
            }
            "TakeoverAfterDisconnect" => {
                self.event == "commit" && self.had_disconnect_abort && self.committed == IMG_B
            }
            "InterruptedUpload" => {
                self.event == "disconnect_abort" || self.event == "timeout_abort"
            }
            "BothClientsSuccess" => self.completed_a && self.completed_b,
            "AuthDenied" => self.event == "auth_denied",
            _ => false,
        }
    }

    fn to_itf_value(&self) -> Value {
        let msg_val = |m: &ModelMessage| {
            json!({
                "peer": { "#bigint": m.peer.to_string() },
                "gen": { "#bigint": m.generation.to_string() },
                "kind": m.kind,
                "payload": { "#bigint": m.payload.to_string() },
            })
        };
        let pending_vec: Vec<Value> = self.pending.iter().map(msg_val).collect();
        json!({
            "#meta": { "index": self.index },
            "s": {
                "connA": self.conn_a,
                "connB": self.conn_b,
                "genA": { "#bigint": self.gen_a.to_string() },
                "genB": { "#bigint": self.gen_b.to_string() },
                "authA": self.auth_a,
                "authB": self.auth_b,
                "nextGen": { "#bigint": self.next_gen.to_string() },
                "phase": self.phase,
                "ownerPeer": { "#bigint": self.owner_peer.to_string() },
                "ownerGen": { "#bigint": self.owner_gen.to_string() },
                "activeGrants": { "#bigint": self.active_grants.to_string() },
                "staged": { "#bigint": self.staged.to_string() },
                "committed": { "#bigint": self.committed.to_string() },
                "clock": { "#bigint": self.clock.to_string() },
                "deadline": { "#bigint": self.deadline.to_string() },
                "pending": { "#set": pending_vec },
                "lastDiscarded": msg_val(&self.last_discarded),
                "hadDisconnectAbort": self.had_disconnect_abort,
                "completedA": self.completed_a,
                "completedB": self.completed_b,
                "foreignViolation": self.foreign_violation,
                "retiredViolation": self.retired_violation,
                "authViolation": self.auth_violation,
                "commitViolation": self.commit_violation,
                "event": self.event,
            }
        })
    }
}

fn parse_bigint(v: &Value) -> i64 {
    if let Some(n) = v.as_i64() {
        return n;
    }
    if let Some(s) = v.get("#bigint").and_then(Value::as_str) {
        return s.parse::<i64>().expect("valid #bigint integer");
    }
    panic!("expected integer or #bigint, got {v}");
}

fn parse_set(v: &Value) -> &[Value] {
    v.get("#set")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .expect("expected #set array")
}

fn parse_message(v: &Value) -> ModelMessage {
    ModelMessage {
        peer: u8::try_from(parse_bigint(&v["peer"])).expect("peer u8"),
        generation: u32::try_from(parse_bigint(&v["gen"])).expect("gen u32"),
        kind: v["kind"].as_str().expect("kind str").to_owned(),
        payload: u8::try_from(parse_bigint(&v["payload"])).expect("payload u8"),
    }
}

fn parse_itf_trace(path: &Path) -> Vec<ModelState> {
    let text = fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("failed to read ITF {}: {e}", path.display()));
    let root: Value = serde_json::from_str(&text)
        .unwrap_or_else(|e| panic!("invalid JSON in {}: {e}", path.display()));
    let states = root["states"]
        .as_array()
        .unwrap_or_else(|| panic!("missing states array in {}", path.display()));
    states
        .iter()
        .enumerate()
        .map(|(idx, st)| {
            let s = &st["s"];
            let pending = parse_set(&s["pending"]).iter().map(parse_message).collect();
            ModelState {
                index: st["#meta"]["index"]
                    .as_u64()
                    .map(|n| n as usize)
                    .unwrap_or(idx),
                conn_a: s["connA"].as_bool().expect("connA"),
                conn_b: s["connB"].as_bool().expect("connB"),
                gen_a: u32::try_from(parse_bigint(&s["genA"])).expect("genA"),
                gen_b: u32::try_from(parse_bigint(&s["genB"])).expect("genB"),
                auth_a: s["authA"].as_bool().expect("authA"),
                auth_b: s["authB"].as_bool().expect("authB"),
                next_gen: u32::try_from(parse_bigint(&s["nextGen"])).expect("nextGen"),
                phase: s["phase"].as_str().expect("phase").to_owned(),
                owner_peer: u8::try_from(parse_bigint(&s["ownerPeer"])).expect("ownerPeer"),
                owner_gen: u32::try_from(parse_bigint(&s["ownerGen"])).expect("ownerGen"),
                active_grants: parse_bigint(&s["activeGrants"]),
                staged: u8::try_from(parse_bigint(&s["staged"])).expect("staged"),
                committed: u8::try_from(parse_bigint(&s["committed"])).expect("committed"),
                clock: parse_bigint(&s["clock"]),
                deadline: parse_bigint(&s["deadline"]),
                pending,
                last_discarded: parse_message(&s["lastDiscarded"]),
                had_disconnect_abort: s["hadDisconnectAbort"]
                    .as_bool()
                    .expect("hadDisconnectAbort"),
                completed_a: s["completedA"].as_bool().expect("completedA"),
                completed_b: s["completedB"].as_bool().expect("completedB"),
                foreign_violation: s["foreignViolation"].as_bool().expect("foreignViolation"),
                retired_violation: s["retiredViolation"].as_bool().expect("retiredViolation"),
                auth_violation: s["authViolation"].as_bool().expect("authViolation"),
                commit_violation: s["commitViolation"].as_bool().expect("commitViolation"),
                event: s["event"].as_str().expect("event").to_owned(),
            }
        })
        .collect()
}

/// Parse a TLA+ record literal `[peer |-> 1, gen |-> 1, kind |-> "start", payload |-> 1]`.
fn parse_tla_message(raw: &str) -> ModelMessage {
    let inner = raw
        .trim()
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or_else(|| panic!("invalid TLA+ message record: {raw}"));
    let mut peer = None;
    let mut generation = None;
    let mut kind = None;
    let mut payload = None;
    for part in inner.split(',') {
        let (k, v) = part
            .split_once("|->")
            .unwrap_or_else(|| panic!("invalid TLA+ field in message: {part}"));
        let k = k.trim();
        let v = v.trim();
        match k {
            "peer" => peer = Some(v.parse::<u8>().expect("tla msg peer")),
            "gen" => generation = Some(v.parse::<u32>().expect("tla msg gen")),
            "kind" => {
                kind = Some(
                    v.strip_prefix('"')
                        .and_then(|s| s.strip_suffix('"'))
                        .expect("tla msg kind string")
                        .to_owned(),
                )
            }
            "payload" => payload = Some(v.parse::<u8>().expect("tla msg payload")),
            other => panic!("unexpected TLA+ message field: {other}"),
        }
    }
    ModelMessage {
        peer: peer.expect("peer"),
        generation: generation.expect("gen"),
        kind: kind.expect("kind"),
        payload: payload.expect("payload"),
    }
}

fn parse_tla_message_set(raw: &str) -> BTreeSet<ModelMessage> {
    let inner = raw
        .trim()
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .unwrap_or_else(|| panic!("invalid TLA+ set: {raw}"))
        .trim();
    let mut set = BTreeSet::new();
    if inner.is_empty() {
        return set;
    }
    let mut depth = 0usize;
    let mut start = None;
    for (idx, ch) in inner.char_indices() {
        match ch {
            '[' => {
                if depth == 0 {
                    start = Some(idx);
                }
                depth += 1;
            }
            ']' => {
                depth -= 1;
                if depth == 0 {
                    let s = start.take().expect("matching '['");
                    set.insert(parse_tla_message(&inner[s..=idx]));
                }
            }
            _ => {}
        }
    }
    set
}

fn parse_tla_bool(raw: &str) -> bool {
    match raw.trim() {
        "TRUE" => true,
        "FALSE" => false,
        other => panic!("invalid TLA+ bool: {other}"),
    }
}

fn parse_tla_str(raw: &str) -> String {
    raw.trim()
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or_else(|| panic!("invalid TLA+ string: {raw}"))
        .to_owned()
}

/// Split a TLA+ record body on top-level commas (outside nested `[...]`, `{...}`, and `"..."`).
fn split_top_level_commas(body: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut in_str = false;
    let mut start = 0usize;
    for (idx, ch) in body.char_indices() {
        match ch {
            '"' => in_str = !in_str,
            '[' | '{' if !in_str => depth += 1,
            ']' | '}' if !in_str => depth = depth.saturating_sub(1),
            ',' if !in_str && depth == 0 => {
                let seg = body[start..idx].trim();
                if !seg.is_empty() {
                    parts.push(seg);
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    let tail = body[start..].trim();
    if !tail.is_empty() {
        parts.push(tail);
    }
    parts
}

/// Parse TLC's counterexample / observation trace stdout into `Vec<ModelState>`.
fn parse_tlc_stdout_trace(stdout: &str) -> Vec<ModelState> {
    let mut states = Vec::new();
    let lines: Vec<&str> = stdout.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i].trim();
        if line.starts_with("State ") && line.contains(':') {
            i += 1;
            let mut block = String::new();
            while i < lines.len() {
                let l = lines[i].trim();
                if l.is_empty() {
                    break;
                }
                if !block.is_empty() {
                    block.push(' ');
                }
                block.push_str(l);
                i += 1;
            }
            let body = block
                .strip_prefix("s = [")
                .and_then(|b| b.strip_suffix(']'))
                .unwrap_or_else(|| panic!("unexpected TLC state block:\n{block}"));

            let mut conn_a = None;
            let mut conn_b = None;
            let mut gen_a = None;
            let mut gen_b = None;
            let mut auth_a = None;
            let mut auth_b = None;
            let mut next_gen = None;
            let mut phase = None;
            let mut owner_peer = None;
            let mut owner_gen = None;
            let mut active_grants = None;
            let mut staged = None;
            let mut committed = None;
            let mut clock = None;
            let mut deadline = None;
            let mut pending = None;
            let mut last_discarded = None;
            let mut had_disconnect_abort = None;
            let mut completed_a = None;
            let mut completed_b = None;
            let mut foreign_violation = None;
            let mut retired_violation = None;
            let mut auth_violation = None;
            let mut commit_violation = None;
            let mut event = None;

            for field_entry in split_top_level_commas(body) {
                let (k, v) = field_entry
                    .split_once("|->")
                    .unwrap_or_else(|| panic!("invalid TLC field entry: {field_entry}"));
                let k = k.trim();
                let v = v.trim();
                match k {
                    "connA" => conn_a = Some(parse_tla_bool(v)),
                    "connB" => conn_b = Some(parse_tla_bool(v)),
                    "genA" => gen_a = Some(v.parse::<u32>().expect("genA")),
                    "genB" => gen_b = Some(v.parse::<u32>().expect("genB")),
                    "authA" => auth_a = Some(parse_tla_bool(v)),
                    "authB" => auth_b = Some(parse_tla_bool(v)),
                    "nextGen" => next_gen = Some(v.parse::<u32>().expect("nextGen")),
                    "phase" => phase = Some(parse_tla_str(v)),
                    "ownerPeer" => owner_peer = Some(v.parse::<u8>().expect("ownerPeer")),
                    "ownerGen" => owner_gen = Some(v.parse::<u32>().expect("ownerGen")),
                    "activeGrants" => active_grants = Some(v.parse::<i64>().expect("activeGrants")),
                    "staged" => staged = Some(v.parse::<u8>().expect("staged")),
                    "committed" => committed = Some(v.parse::<u8>().expect("committed")),
                    "clock" => clock = Some(v.parse::<i64>().expect("clock")),
                    "deadline" => deadline = Some(v.parse::<i64>().expect("deadline")),
                    "pending" => pending = Some(parse_tla_message_set(v)),
                    "lastDiscarded" => last_discarded = Some(parse_tla_message(v)),
                    "hadDisconnectAbort" => had_disconnect_abort = Some(parse_tla_bool(v)),
                    "completedA" => completed_a = Some(parse_tla_bool(v)),
                    "completedB" => completed_b = Some(parse_tla_bool(v)),
                    "foreignViolation" => foreign_violation = Some(parse_tla_bool(v)),
                    "retiredViolation" => retired_violation = Some(parse_tla_bool(v)),
                    "authViolation" => auth_violation = Some(parse_tla_bool(v)),
                    "commitViolation" => commit_violation = Some(parse_tla_bool(v)),
                    "event" => event = Some(parse_tla_str(v)),
                    other => panic!("unexpected TLC state field: {other}"),
                }
            }

            let index = states.len();
            states.push(ModelState {
                index,
                conn_a: conn_a.expect("connA"),
                conn_b: conn_b.expect("connB"),
                gen_a: gen_a.expect("genA"),
                gen_b: gen_b.expect("genB"),
                auth_a: auth_a.expect("authA"),
                auth_b: auth_b.expect("authB"),
                next_gen: next_gen.expect("nextGen"),
                phase: phase.expect("phase"),
                owner_peer: owner_peer.expect("ownerPeer"),
                owner_gen: owner_gen.expect("ownerGen"),
                active_grants: active_grants.expect("activeGrants"),
                staged: staged.expect("staged"),
                committed: committed.expect("committed"),
                clock: clock.expect("clock"),
                deadline: deadline.expect("deadline"),
                pending: pending.expect("pending"),
                last_discarded: last_discarded.expect("lastDiscarded"),
                had_disconnect_abort: had_disconnect_abort.expect("hadDisconnectAbort"),
                completed_a: completed_a.expect("completedA"),
                completed_b: completed_b.expect("completedB"),
                foreign_violation: foreign_violation.expect("foreignViolation"),
                retired_violation: retired_violation.expect("retiredViolation"),
                auth_violation: auth_violation.expect("authViolation"),
                commit_violation: commit_violation.expect("commitViolation"),
                event: event.expect("event"),
            });
        } else {
            i += 1;
        }
    }
    assert!(
        !states.is_empty(),
        "TLC output contained no parsed trace states:\n{stdout}"
    );
    states
}

fn write_itf_trace(path: &Path, states: &[ModelState]) {
    let doc = json!({
        "#meta": {
            "format": "ITF",
            "source": "specs/connections.qnt",
            "status": "ok",
        },
        "vars": ["s"],
        "states": states.iter().map(ModelState::to_itf_value).collect::<Vec<_>>(),
    });
    let text = serde_json::to_string_pretty(&doc).expect("serialize ITF JSON");
    fs::write(path, text).unwrap_or_else(|e| panic!("write ITF {}: {e}", path.display()));
}

// ---- Fixture generation / caching ----

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

fn spec_digest(root: &Path) -> String {
    let mut hasher = Sha256::new();
    let bytes = fs::read(root.join("specs/connections.qnt"))
        .unwrap_or_else(|e| panic!("read specs/connections.qnt: {e}"));
    hasher.update(b"od102-itf-v1");
    hasher.update(bytes);
    hasher.update(SEED.to_le_bytes());
    hasher.update((MAX_STEPS as u64).to_le_bytes());
    hasher.update((EXPECTED_TRACE_COUNT as u64).to_le_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

#[derive(Clone, Debug)]
enum QuintRunner {
    LocalBinary,
    Npx,
}

impl QuintRunner {
    fn command(&self, cwd: &Path) -> Command {
        let mut cmd = match self {
            Self::LocalBinary => Command::new("quint"),
            Self::Npx => {
                let mut c = Command::new("npx");
                c.args(["--yes", "--package", QUINT_PKG, "quint"]);
                c
            }
        };
        cmd.current_dir(cwd);
        cmd
    }
}

enum FixtureState {
    Ready(PathBuf, PathBuf),
    Unavailable(String),
}

fn env_truthy(var: &str) -> bool {
    matches!(
        std::env::var(var).as_deref(),
        Ok("1") | Ok("true") | Ok("TRUE") | Ok("yes")
    )
}

fn require_quint() -> bool {
    env_truthy("OD_REQUIRE_QUINT") || env_truthy("OD102_REQUIRE_QUINT")
}

fn detect_quint_runner(root: &Path) -> Result<QuintRunner, String> {
    if let Ok(out) = Command::new("quint")
        .arg("--version")
        .current_dir(root)
        .output()
    {
        if out.status.success() {
            return Ok(QuintRunner::LocalBinary);
        }
    }

    match Command::new("npx")
        .args(["--yes", "--package", QUINT_PKG, "quint", "--version"])
        .current_dir(root)
        .output()
    {
        Ok(out) if out.status.success() => Ok(QuintRunner::Npx),
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let first_line = stderr.lines().next().unwrap_or("unknown npx error").trim();
            Err(format!(
                "local `quint` not found and `npx {QUINT_PKG}` failed ({first_line})"
            ))
        }
        Err(err) => Err(format!(
            "neither local `quint` nor `npx` is available on PATH ({err})"
        )),
    }
}

fn ensure_quint_fixtures() -> Option<&'static (PathBuf, PathBuf)> {
    static FIXTURES: OnceLock<FixtureState> = OnceLock::new();
    let state = FIXTURES.get_or_init(|| {
        let root = workspace_root();
        let base_dir = std::env::var_os("OD102_ITF_CACHE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| root.join("target/od102-itf"));
        let witnesses_dir = base_dir.join("witnesses");
        let traces_dir = base_dir.join("traces");
        let stamp_path = base_dir.join("manifest.sha256");
        let expected_stamp = spec_digest(&root);

        let cache_valid = fs::read_to_string(&stamp_path)
            .map(|s| s.trim() == expected_stamp)
            .unwrap_or(false)
            && OBSERVATIONS
                .iter()
                .all(|w| witnesses_dir.join(format!("{w}.itf.json")).exists())
            && (0..EXPECTED_TRACE_COUNT)
                .all(|i| traces_dir.join(format!("trace_{i}.itf.json")).exists());

        if cache_valid {
            return FixtureState::Ready(witnesses_dir, traces_dir);
        }

        let runner = match detect_quint_runner(&root) {
            Ok(r) => r,
            Err(reason) => {
                if require_quint() {
                    panic!(
                        "OD_REQUIRE_QUINT/OD102_REQUIRE_QUINT is set, cache {} is missing/stale, and Quint is unavailable: {reason}",
                        base_dir.display()
                    );
                }
                return FixtureState::Unavailable(reason);
            }
        };

        let _ = fs::remove_dir_all(&base_dir);
        fs::create_dir_all(&witnesses_dir).expect("create witnesses dir");
        fs::create_dir_all(&traces_dir).expect("create traces dir");
        let tlc_work_dir = base_dir.join("tlc-work");
        fs::create_dir_all(&tlc_work_dir).expect("create tlc work dir");

        let spec = root.join("specs/connections.qnt");
        let spec_str = spec.to_str().expect("utf8 spec path");

        for witness in OBSERVATIONS {
            let out_file = witnesses_dir.join(format!("{witness}.itf.json"));
            if uses_tlc_witness(witness) {
                let mut last_stdout = String::new();
                let mut last_stderr = String::new();
                let mut succeeded = false;
                for attempt in 0..4 {
                    if attempt > 0 {
                        std::thread::sleep(std::time::Duration::from_secs(1));
                    }
                    let output = runner
                        .command(&tlc_work_dir)
                        .args([
                            "verify",
                            spec_str,
                            "--backend=tlc",
                            &format!("--observation={witness}"),
                        ])
                        .output()
                        .expect("invoke quint verify --backend=tlc for observation witness");
                    last_stdout = String::from_utf8_lossy(&output.stdout).into_owned();
                    last_stderr = String::from_utf8_lossy(&output.stderr).into_owned();
                    if output.status.success() {
                        succeeded = true;
                        break;
                    }
                    let transient = last_stdout.contains("Address already in use")
                        || last_stderr.contains("Address already in use")
                        || last_stdout.contains("Connection dropped")
                        || last_stderr.contains("Connection dropped");
                    if !transient {
                        break;
                    }
                }
                assert!(
                    succeeded,
                    "quint TLC witness {witness} failed:\nstdout: {last_stdout}\nstderr: {last_stderr}"
                );
                let states = parse_tlc_stdout_trace(&last_stdout);
                assert!(
                    states
                        .last()
                        .is_some_and(|st| st.matches_observation(witness)),
                    "TLC witness for {witness} did not terminate in observation state"
                );
                write_itf_trace(&out_file, &states);
            } else {
                let output = runner
                    .command(&root)
                    .args([
                        "run",
                        spec_str,
                        "--backend=typescript",
                        &format!("--seed={SEED}"),
                        &format!("--max-steps={MAX_STEPS}"),
                        "--max-samples=10000",
                        &format!("--observation={witness}"),
                        &format!("--out-itf={}", out_file.to_str().expect("utf8 out path")),
                    ])
                    .output()
                    .expect("invoke quint run for observation witness");
                assert!(
                    output.status.success(),
                    "quint witness {witness} failed: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                assert!(
                    out_file.exists(),
                    "quint did not write witness file {}",
                    out_file.display()
                );
            }
        }

        let _ = fs::remove_dir_all(&tlc_work_dir);

        let pattern = traces_dir.join("trace_{seq}.itf.json");
        let output = runner
            .command(&root)
            .args([
                "run",
                spec_str,
                "--backend=typescript",
                &format!("--seed={SEED}"),
                &format!("--max-steps={MAX_STEPS}"),
                &format!("--max-samples={EXPECTED_TRACE_COUNT}"),
                &format!("--n-traces={EXPECTED_TRACE_COUNT}"),
                &format!("--out-itf={}", pattern.to_str().expect("utf8 pattern")),
            ])
            .output()
            .expect("invoke quint for seeded traces");
        assert!(
            output.status.success(),
            "quint {EXPECTED_TRACE_COUNT}-trace generation failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        let actual_count = fs::read_dir(&traces_dir)
            .expect("read traces dir")
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".itf.json"))
            .count();
        assert_eq!(
            actual_count, EXPECTED_TRACE_COUNT,
            "expected exactly {EXPECTED_TRACE_COUNT} generated ITF traces, found {actual_count}"
        );

        fs::write(&stamp_path, expected_stamp).expect("write manifest stamp");
        FixtureState::Ready(witnesses_dir, traces_dir)
    });

    match state {
        FixtureState::Ready(w, t) => {
            static READY_PATHS: OnceLock<(PathBuf, PathBuf)> = OnceLock::new();
            Some(READY_PATHS.get_or_init(|| (w.clone(), t.clone())))
        }
        FixtureState::Unavailable(reason) => {
            eprintln!(
                "note: skipping OD-102 Quint ITF replay ({reason}); install `quint`, pre-populate target/od102-itf, or set OD102_ITF_CACHE_DIR (set OD_REQUIRE_QUINT=1 or OD102_REQUIRE_QUINT=1 to fail hard)"
            );
            None
        }
    }
}

// ---- Real od_device + od_crypto_rust production adapter helpers ----

fn block_on<F: Future>(fut: F) -> F::Output {
    let mut fut = pin!(fut);
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    loop {
        if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
            return v;
        }
    }
}

struct SeqRng(u8);
impl RandomSource for SeqRng {
    type Error = ();

    fn fill_random(&mut self, dest: &mut [u8]) -> Result<(), ()> {
        for b in dest.iter_mut() {
            self.0 = self.0.wrapping_add(1);
            *b = self.0;
        }
        Ok(())
    }
}

struct TestCrypto(u8);
impl BoardCrypto for TestCrypto {
    fn fill_auth_random(&mut self, dest: &mut [u8]) -> bool {
        for b in dest.iter_mut() {
            self.0 = self.0.wrapping_add(1);
            *b = self.0;
        }
        true
    }

    fn aes_engine(&self) -> &dyn od_device::control::BlockCipher128 {
        &od_crypto_rust::SoftwareAes128
    }

    fn p256_engine(&self) -> &dyn od_device::control::P256Provider {
        &od_crypto_rust::sec2::ecdh::SoftwareP256
    }
}

struct TestControl {
    crypto: TestCrypto,
    ident: DeviceIdentConfig,
}

impl DeviceControl for TestControl {
    type Crypto = TestCrypto;

    fn board_crypto(&self) -> &Self::Crypto {
        &self.crypto
    }

    fn board_crypto_mut(&mut self) -> &mut Self::Crypto {
        &mut self.crypto
    }

    fn ident(&self) -> DeviceIdentConfig {
        self.ident
    }

    fn current_config(&self) -> &[u8] {
        &[]
    }

    async fn commit_config(
        &mut self,
        _blob: &[u8],
    ) -> Result<(), od_device::control::ControlCommitError> {
        Ok(())
    }

    fn reboot(&mut self) -> ! {
        unreachable!("replay harness does not reboot")
    }
}

fn make_locked_config() -> DeviceSecurityConfig {
    DeviceSecurityConfig {
        encryption_enabled: true,
        encryption_key: MASTER_KEY,
        session_timeout_seconds: AUTH_TIMEOUT_S,
        flags: 0,
        reset_pin: 0xFF,
    }
}

fn authenticate_v1(
    sec: &mut ConnectionSecurity,
    ctrl: &mut TestControl,
    cli_backend: &mut RustCryptoBackend<SeqRng, 4>,
    now_ms: u64,
) -> V1SessionState {
    let mut scratch = [0u8; 256];
    let mut plain_out = [0u8; 256];
    let mut auth_client = V1AuthClient::new(MASTER_KEY);

    let mut req1 = [0u8; 8];
    let req1_len = V1AuthClient::encode_challenge_request(&mut req1).expect("encode challenge");
    let mut challenge_reply = Vec::new();
    let res1 = block_on(sec.handle_ingress(
        &req1[..req1_len],
        now_ms,
        false,
        ctrl,
        &mut scratch,
        &mut plain_out,
        async |frag| -> Result<(), ()> {
            challenge_reply.extend_from_slice(frag);
            Ok(())
        },
    ))
    .expect("challenge ingress");
    assert!(matches!(res1, ConnectionIngress::Consumed));

    let mut req2 = [0u8; 64];
    let req2_len = auth_client
        .handle_challenge(cli_backend, &challenge_reply, &mut req2)
        .expect("client handle challenge");
    let mut verify_reply = Vec::new();
    let res2 = block_on(sec.handle_ingress(
        &req2[..req2_len],
        now_ms + 10,
        false,
        ctrl,
        &mut scratch,
        &mut plain_out,
        async |frag| -> Result<(), ()> {
            verify_reply.extend_from_slice(frag);
            Ok(())
        },
    ))
    .expect("verify ingress");
    assert!(matches!(res2, ConnectionIngress::Consumed));

    let session = auth_client
        .verify_proof::<()>(&verify_reply)
        .expect("verify device proof");
    cli_backend
        .set_key::<()>(KeySlot(0), session.session_key)
        .expect("set tx key");
    cli_backend
        .set_key::<()>(KeySlot(1), session.session_key)
        .expect("set rx key");
    session
}

fn peer_index(peer: u8) -> usize {
    match peer {
        PEER_A => 0,
        PEER_B => 1,
        other => panic!("unexpected peer id {other}"),
    }
}

fn payload_for_peer(peer: u8) -> [u8; 6] {
    match peer {
        PEER_A => PAYLOAD_A,
        PEER_B => PAYLOAD_B,
        other => panic!("unexpected peer id {other}"),
    }
}

fn committed_bytes(img: u8) -> [u8; 6] {
    match img {
        INIT_IMG => INITIAL_COMMITTED,
        IMG_A => PAYLOAD_A,
        IMG_B => PAYLOAD_B,
        other => panic!("unexpected committed image id {other}"),
    }
}

fn expected_opcode(kind: &str) -> u16 {
    match kind {
        "start" => wire::CMD_DIRECT_WRITE_START as u16,
        "data" => wire::CMD_DIRECT_WRITE_DATA as u16,
        "end" => wire::CMD_DIRECT_WRITE_END as u16,
        other => panic!("unexpected message kind {other:?}"),
    }
}

fn build_plain_command(msg: &ModelMessage) -> Vec<u8> {
    let op = expected_opcode(&msg.kind) as u8;
    match msg.kind.as_str() {
        "start" | "end" => vec![0x00, op],
        "data" => {
            let payload = payload_for_peer(msg.peer);
            let mut frame = Vec::with_capacity(2 + payload.len());
            frame.push(0x00);
            frame.push(op);
            frame.extend_from_slice(&payload);
            frame
        }
        other => panic!("unexpected message kind {other:?}"),
    }
}

fn seal_peer_command(
    session: &mut V1SessionState,
    backend: &mut RustCryptoBackend<SeqRng, 4>,
    msg: &ModelMessage,
    out: &mut [u8],
) -> usize {
    let op = expected_opcode(&msg.kind);
    let payload: &[u8] = match msg.kind.as_str() {
        "data" => match msg.peer {
            PEER_A => &PAYLOAD_A,
            PEER_B => &PAYLOAD_B,
            other => panic!("unexpected peer id {other}"),
        },
        _ => &[],
    };
    session
        .seal_command(backend, op, payload, out)
        .expect("seal v1 command")
}

fn find_delivered_message(prev: &ModelState, curr: &ModelState) -> Result<ModelMessage, String> {
    let removed: Vec<&ModelMessage> = prev.pending.difference(&curr.pending).collect();
    if removed.len() != 1 {
        return Err(format!(
            "expected exactly 1 message removed from pending, found {}",
            removed.len()
        ));
    }
    Ok(removed[0].clone())
}

// ---- Replay Engine ----

struct PeerRuntime {
    sec: ConnectionSecurity,
    cli_backend: RustCryptoBackend<SeqRng, 4>,
    cli_session: Option<V1SessionState>,
}

impl PeerRuntime {
    fn new(rng_seed: u8) -> Self {
        Self {
            sec: ConnectionSecurity::new(make_locked_config()),
            cli_backend: RustCryptoBackend::new(SeqRng(rng_seed)),
            cli_session: None,
        }
    }
}

struct ReplayEnv {
    device: SharedDevice<6>,
    ctrl: TestControl,
    peers: [PeerRuntime; 2],
    committed: [u8; 6],
    staging: [u8; 6],
    staged_len: usize,
    owner_gen: Option<u32>,
    refresh_in_progress: bool,
    now_ms: u64,
}

impl ReplayEnv {
    fn new() -> Self {
        let mut device = SharedDevice::<6>::new(DISPLAY_6B).expect("6-byte display init");
        let _ = device.set_pipe_limits(od_device::PIPE_BLE_LIMITS);
        let gen_a = device.connect().expect("initial connect A");
        let gen_b = device.connect().expect("initial connect B");
        assert_eq!(gen_a, 1, "SharedDevice initial gen A must be 1");
        assert_eq!(gen_b, 2, "SharedDevice initial gen B must be 2");

        Self {
            device,
            ctrl: TestControl {
                crypto: TestCrypto(0x11),
                ident: DeviceIdentConfig {
                    display: DISPLAY_6B,
                    target: FirmwareTarget::Nrf52840,
                    panel_ic_type: 0x0027,
                    board: Some("od102-quint-replay"),
                },
            },
            peers: [PeerRuntime::new(0x20), PeerRuntime::new(0x60)],
            committed: INITIAL_COMMITTED,
            staging: [0u8; 6],
            staged_len: 0,
            owner_gen: None,
            refresh_in_progress: false,
            now_ms: 1_000,
        }
    }

    fn verify_state(&mut self, st: &ModelState, ctx: &str) -> Result<(), String> {
        if st.foreign_violation || st.retired_violation || st.auth_violation || st.commit_violation
        {
            return Err(format!(
                "{ctx}: model safety violation flag set (foreign={}, retired={}, auth={}, commit={})",
                st.foreign_violation, st.retired_violation, st.auth_violation, st.commit_violation
            ));
        }

        let expected_active = st.phase != "idle";
        if self.device.is_upload_active() != expected_active {
            return Err(format!(
                "{ctx}: SharedDevice::is_upload_active()={} != model active={expected_active} (phase={:?})",
                self.device.is_upload_active(),
                st.phase
            ));
        }

        let expected_owner = if expected_active {
            Some(st.owner_gen)
        } else {
            None
        };
        if self.owner_gen != expected_owner {
            return Err(format!(
                "{ctx}: owner_gen={:?} != expected {:?}",
                self.owner_gen, expected_owner
            ));
        }

        let expected_refreshing = st.phase == "refreshing";
        if self.refresh_in_progress != expected_refreshing {
            return Err(format!(
                "{ctx}: refresh_in_progress={} != expected {expected_refreshing}",
                self.refresh_in_progress
            ));
        }

        let expected_committed = committed_bytes(st.committed);
        if self.committed != expected_committed {
            return Err(format!(
                "{ctx}: committed={:?} != expected {:?} (model committed={})",
                self.committed, expected_committed, st.committed
            ));
        }

        match st.staged {
            0 => {
                if self.staged_len != 0 || self.staging != [0u8; 6] {
                    return Err(format!(
                        "{ctx}: expected empty staging, got len={} bytes={:?}",
                        self.staged_len, self.staging
                    ));
                }
            }
            IMG_A => {
                if self.staged_len != 6 || self.staging != PAYLOAD_A {
                    return Err(format!(
                        "{ctx}: expected PAYLOAD_A staged, got len={} bytes={:?}",
                        self.staged_len, self.staging
                    ));
                }
            }
            IMG_B => {
                if self.staged_len != 6 || self.staging != PAYLOAD_B {
                    return Err(format!(
                        "{ctx}: expected PAYLOAD_B staged, got len={} bytes={:?}",
                        self.staged_len, self.staging
                    ));
                }
            }
            other => return Err(format!("{ctx}: unexpected model staged value {other}")),
        }

        let auth_a = self.peers[0].sec.is_authenticated(self.now_ms);
        let auth_b = self.peers[1].sec.is_authenticated(self.now_ms);
        if auth_a != st.auth_a || auth_b != st.auth_b {
            return Err(format!(
                "{ctx}: auth mismatch rust=({auth_a}, {auth_b}) != model=({}, {})",
                st.auth_a, st.auth_b
            ));
        }

        Ok(())
    }

    /// Seal a command on the live authenticated peer and unseal it through
    /// `ConnectionSecurity::handle_ingress`, asserting `ConnectionIngress::Forward`
    /// with `ReplyProtection::V1(expected_op)`.
    fn unseal_authenticated_command(
        &mut self,
        msg: &ModelMessage,
        ctx: &str,
    ) -> Result<Vec<u8>, String> {
        let idx = peer_index(msg.peer);
        let mut sealed = [0u8; 128];
        let sealed_len = {
            let p = &mut self.peers[idx];
            let session = p
                .cli_session
                .as_mut()
                .ok_or_else(|| format!("{ctx}: missing V1SessionState for peer {}", msg.peer))?;
            seal_peer_command(session, &mut p.cli_backend, msg, &mut sealed)
        };

        let mut scratch = [0u8; 256];
        let mut plain_out = [0u8; 256];
        let mut emitted = Vec::new();
        let ingress = block_on(self.peers[idx].sec.handle_ingress(
            &sealed[..sealed_len],
            self.now_ms,
            self.device.is_upload_active(),
            &mut self.ctrl,
            &mut scratch,
            &mut plain_out,
            async |frag| -> Result<(), ()> {
                emitted.extend_from_slice(frag);
                Ok(())
            },
        ))
        .map_err(|()| format!("{ctx}: ConnectionSecurity::handle_ingress error"))?;

        match ingress {
            ConnectionIngress::Forward { slice, protection } => {
                let expected_prot = ReplyProtection::V1(expected_opcode(&msg.kind));
                if protection != expected_prot {
                    return Err(format!(
                        "{ctx}: unexpected ReplyProtection {protection:?}, expected {expected_prot:?}"
                    ));
                }
                if !emitted.is_empty() {
                    return Err(format!(
                        "{ctx}: forwarded command unexpectedly emitted early reply {emitted:?}"
                    ));
                }
                Ok(slice.to_vec())
            }
            ConnectionIngress::Consumed => Err(format!(
                "{ctx}: authenticated command was unexpectedly consumed with reply {emitted:?}"
            )),
            ConnectionIngress::Teardown => {
                Err(format!("{ctx}: authenticated command triggered Teardown"))
            }
        }
    }
}

/// Probe `SharedDevice<6>` on a premature `CMD_DIRECT_WRITE_END` while `Receiving`
/// with 0 bytes staged: `DirectReceiver` returns `[RESP_NACK, CMD_DIRECT_WRITE_END]`
/// with `abort_pending == true` and never touches the committed image.
fn verify_premature_owner_end_probe(owner_gen_target: u32, end_slice: &[u8]) -> Result<(), String> {
    let mut probe = SharedDevice::<6>::new(DISPLAY_6B).expect("probe display init");
    let mut g = 0;
    while g < owner_gen_target {
        let prev = g;
        g = probe.connect().expect("probe connect");
        if prev > 0 && g < owner_gen_target {
            let _ = probe.disconnect(prev);
        }
    }
    assert_eq!(g, owner_gen_target);

    let start = [0x00, wire::CMD_DIRECT_WRITE_START as u8];
    let start_reply = probe
        .on_request_with_sink(g, &start, |_, _| {})
        .map_err(|e| format!("probe start failed: {e:?}"))?;
    if !start_reply.begin_frame_pending {
        return Err("probe start did not begin frame".into());
    }

    let end_reply = probe
        .on_request_with_sink(g, end_slice, |_, _| {})
        .map_err(|e| format!("probe premature end failed: {e:?}"))?;
    let expected = [wire::RESP_NACK as u8, wire::CMD_DIRECT_WRITE_END as u8];
    if end_reply.response() != expected {
        return Err(format!(
            "probe premature END reply {:?} != expected {:?}",
            end_reply.response(),
            expected
        ));
    }
    if !end_reply.abort_pending || end_reply.refresh_pending || probe.is_upload_active() {
        return Err(format!(
            "probe premature END expected abort_pending=true, refresh_pending=false, active=false; got abort={}, refresh={}, active={}",
            end_reply.abort_pending,
            end_reply.refresh_pending,
            probe.is_upload_active()
        ));
    }
    Ok(())
}

fn replay_trace(trace_name: &str, states: &[ModelState]) -> Result<(), String> {
    assert!(!states.is_empty(), "{trace_name}: empty trace");
    let mut env = ReplayEnv::new();
    env.verify_state(
        &states[0],
        &format!("seed={SEED} trace={trace_name} step=0 event=\"init\""),
    )?;

    for i in 1..states.len() {
        let prev = &states[i - 1];
        let curr = &states[i];
        if curr.is_stutter_of(prev) {
            continue;
        }

        let step = curr.index;
        let ev = curr.event.as_str();
        let ctx = format!("seed={SEED} trace={trace_name} step={step} event={ev:?}");

        match ev {
            "auth" => {
                let peer = if !prev.auth_a && curr.auth_a {
                    PEER_A
                } else if !prev.auth_b && curr.auth_b {
                    PEER_B
                } else {
                    return Err(format!(
                        "{ctx}: could not determine newly authenticated peer"
                    ));
                };
                let idx = peer_index(peer);
                let session = authenticate_v1(
                    &mut env.peers[idx].sec,
                    &mut env.ctrl,
                    &mut env.peers[idx].cli_backend,
                    env.now_ms,
                );
                env.peers[idx].cli_session = Some(session);
                env.now_ms += 20;
            }
            "enqueue" => {
                let added: Vec<&ModelMessage> = curr.pending.difference(&prev.pending).collect();
                if added.len() != 1 {
                    return Err(format!(
                        "{ctx}: expected 1 newly enqueued message, found {}",
                        added.len()
                    ));
                }
                let msg = added[0];
                if msg.generation != prev.cur_gen(msg.peer) {
                    return Err(format!(
                        "{ctx}: enqueued message gen={} != peer {} current gen={}",
                        msg.generation,
                        msg.peer,
                        prev.cur_gen(msg.peer)
                    ));
                }
            }
            "stale_discard" => {
                let msg = find_delivered_message(prev, curr).map_err(|e| format!("{ctx}: {e}"))?;
                if msg != curr.last_discarded {
                    return Err(format!(
                        "{ctx}: delivered {msg:?} != lastDiscarded {:?}",
                        curr.last_discarded
                    ));
                }
                let frame = build_plain_command(&msg);
                let mut sink_called = false;
                let res = env
                    .device
                    .on_request_with_sink(msg.generation, &frame, |_, _| {
                        sink_called = true;
                    });
                if res != Err(DeviceError::RetiredConnection) {
                    return Err(format!(
                        "{ctx}: retired gen={} must fail with RetiredConnection, got {res:?}",
                        msg.generation
                    ));
                }
                if sink_called {
                    return Err(format!("{ctx}: retired request unexpectedly invoked sink"));
                }
            }
            "auth_denied" => {
                let msg = find_delivered_message(prev, curr).map_err(|e| format!("{ctx}: {e}"))?;
                if msg != curr.last_discarded {
                    return Err(format!(
                        "{ctx}: delivered {msg:?} != lastDiscarded {:?}",
                        curr.last_discarded
                    ));
                }
                let idx = peer_index(msg.peer);
                let frame = build_plain_command(&msg);
                let mut scratch = [0u8; 256];
                let mut plain_out = [0u8; 256];
                let mut reply = Vec::new();
                let ingress = block_on(env.peers[idx].sec.handle_ingress(
                    &frame,
                    env.now_ms,
                    env.device.is_upload_active(),
                    &mut env.ctrl,
                    &mut scratch,
                    &mut plain_out,
                    async |frag| -> Result<(), ()> {
                        reply.extend_from_slice(frag);
                        Ok(())
                    },
                ))
                .map_err(|()| format!("{ctx}: ConnectionSecurity::handle_ingress error"))?;
                if !matches!(ingress, ConnectionIngress::Consumed) {
                    return Err(format!(
                        "{ctx}: unauthenticated command was not consumed by ConnectionSecurity"
                    ));
                }
                let expected = [
                    0x00,
                    expected_opcode(&msg.kind) as u8,
                    wire::RESP_AUTH_REQUIRED as u8,
                ];
                if reply != expected {
                    return Err(format!(
                        "{ctx}: auth_denied reply {reply:?} != expected {expected:?}"
                    ));
                }
            }
            "busy" => {
                let msg = find_delivered_message(prev, curr).map_err(|e| format!("{ctx}: {e}"))?;
                if msg.kind != "start" {
                    return Err(format!(
                        "{ctx}: busy event for non-start kind {:?}",
                        msg.kind
                    ));
                }
                let slice = env.unseal_authenticated_command(&msg, &ctx)?;
                let mut sink_called = false;
                let reply = env
                    .device
                    .on_request_with_sink(msg.generation, &slice, |_, _| {
                        sink_called = true;
                    })
                    .map_err(|e| format!("{ctx}: SharedDevice busy START error: {e:?}"))?;
                if sink_called
                    || reply.begin_frame_pending
                    || reply.abort_pending
                    || reply.refresh_pending
                {
                    return Err(format!(
                        "{ctx}: busy START mutated lifecycle (sink={sink_called}, begin={}, abort={}, refresh={})",
                        reply.begin_frame_pending, reply.abort_pending, reply.refresh_pending
                    ));
                }
                let is_owner_refreshing = prev.phase == "refreshing"
                    && msg.peer == prev.owner_peer
                    && msg.generation == prev.owner_gen;
                if is_owner_refreshing {
                    let expected = [wire::RESP_NACK as u8, wire::CMD_DIRECT_WRITE_START as u8];
                    if reply.response() != expected {
                        return Err(format!(
                            "{ctx}: owner START while refreshing reply {:?} != expected {:?}",
                            reply.response(),
                            expected
                        ));
                    }
                } else {
                    let expected = [
                        wire::RESP_NACK as u8,
                        wire::CMD_DIRECT_WRITE_START as u8,
                        wire::OD_ERR_PANEL_BUSY as u8,
                    ];
                    if reply.response() != expected {
                        return Err(format!(
                            "{ctx}: busy START reply {:?} != expected {:?}",
                            reply.response(),
                            expected
                        ));
                    }
                }
            }
            "start_grant" => {
                let msg = find_delivered_message(prev, curr).map_err(|e| format!("{ctx}: {e}"))?;
                if msg.kind != "start" {
                    return Err(format!(
                        "{ctx}: start_grant for non-start kind {:?}",
                        msg.kind
                    ));
                }
                let slice = env.unseal_authenticated_command(&msg, &ctx)?;
                let reply = env
                    .device
                    .on_request_with_sink(msg.generation, &slice, |_, _| {})
                    .map_err(|e| format!("{ctx}: SharedDevice start_grant error: {e:?}"))?;
                let expected = [wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8];
                if reply.response() != expected || !reply.begin_frame_pending {
                    return Err(format!(
                        "{ctx}: start_grant mismatch reply={:?} begin_frame_pending={}",
                        reply.response(),
                        reply.begin_frame_pending
                    ));
                }
                env.owner_gen = Some(msg.generation);
                env.staging = [0u8; 6];
                env.staged_len = 0;
                env.refresh_in_progress = false;
            }
            "start_replace" => {
                let msg = find_delivered_message(prev, curr).map_err(|e| format!("{ctx}: {e}"))?;
                if msg.kind != "start" {
                    return Err(format!(
                        "{ctx}: start_replace for non-start kind {:?}",
                        msg.kind
                    ));
                }
                let slice = env.unseal_authenticated_command(&msg, &ctx)?;
                let reply = env
                    .device
                    .on_request_with_sink(msg.generation, &slice, |_, _| {})
                    .map_err(|e| format!("{ctx}: SharedDevice start_replace error: {e:?}"))?;
                let expected = [wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_START as u8];
                if reply.response() != expected
                    || !reply.begin_frame_pending
                    || !reply.abort_pending
                {
                    return Err(format!(
                        "{ctx}: start_replace mismatch reply={:?} begin_frame_pending={} abort_pending={}",
                        reply.response(),
                        reply.begin_frame_pending,
                        reply.abort_pending
                    ));
                }
                env.owner_gen = Some(msg.generation);
                env.staging = [0u8; 6];
                env.staged_len = 0;
                env.refresh_in_progress = false;
            }
            "data_accept" => {
                let msg = find_delivered_message(prev, curr).map_err(|e| format!("{ctx}: {e}"))?;
                if msg.kind != "data" {
                    return Err(format!(
                        "{ctx}: data_accept for non-data kind {:?}",
                        msg.kind
                    ));
                }
                let slice = env.unseal_authenticated_command(&msg, &ctx)?;
                let mut staged_copy = env.staging;
                let mut written_end = env.staged_len;
                let mut sink_called = false;
                let reply = env
                    .device
                    .on_request_with_sink(msg.generation, &slice, |offset, bytes| {
                        let off = offset as usize;
                        staged_copy[off..off + bytes.len()].copy_from_slice(bytes);
                        written_end = written_end.max(off + bytes.len());
                        sink_called = true;
                    })
                    .map_err(|e| format!("{ctx}: SharedDevice data_accept error: {e:?}"))?;
                let expected = [wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_DATA as u8];
                if reply.response() != expected || !sink_called {
                    return Err(format!(
                        "{ctx}: data_accept mismatch reply={:?} sink_called={sink_called}",
                        reply.response()
                    ));
                }
                env.staging = staged_copy;
                env.staged_len = written_end;
            }
            "data_reject" => {
                let msg = find_delivered_message(prev, curr).map_err(|e| format!("{ctx}: {e}"))?;
                if msg.kind != "data" {
                    return Err(format!(
                        "{ctx}: data_reject for non-data kind {:?}",
                        msg.kind
                    ));
                }
                let slice = env.unseal_authenticated_command(&msg, &ctx)?;
                let mut sink_called = false;
                let reply = env
                    .device
                    .on_request_with_sink(msg.generation, &slice, |_, _| {
                        sink_called = true;
                    })
                    .map_err(|e| format!("{ctx}: SharedDevice data_reject error: {e:?}"))?;
                let expected = [wire::RESP_NACK as u8, wire::CMD_DIRECT_WRITE_DATA as u8];
                if reply.response() != expected || sink_called || reply.abort_pending {
                    return Err(format!(
                        "{ctx}: data_reject mismatch reply={:?} sink_called={sink_called} abort_pending={}",
                        reply.response(),
                        reply.abort_pending
                    ));
                }
            }
            "end_refresh" => {
                let msg = find_delivered_message(prev, curr).map_err(|e| format!("{ctx}: {e}"))?;
                if msg.kind != "end" {
                    return Err(format!(
                        "{ctx}: end_refresh for non-end kind {:?}",
                        msg.kind
                    ));
                }
                let slice = env.unseal_authenticated_command(&msg, &ctx)?;
                let reply = env
                    .device
                    .on_request_with_sink(msg.generation, &slice, |_, _| {})
                    .map_err(|e| format!("{ctx}: SharedDevice end_refresh error: {e:?}"))?;
                let expected = [wire::RESP_ACK as u8, wire::CMD_DIRECT_WRITE_END as u8];
                if reply.response() != expected || !reply.refresh_pending {
                    return Err(format!(
                        "{ctx}: end_refresh mismatch reply={:?} refresh_pending={}",
                        reply.response(),
                        reply.refresh_pending
                    ));
                }
                env.refresh_in_progress = true;
            }
            "end_reject" => {
                let msg = find_delivered_message(prev, curr).map_err(|e| format!("{ctx}: {e}"))?;
                if msg.kind != "end" {
                    return Err(format!("{ctx}: end_reject for non-end kind {:?}", msg.kind));
                }
                let slice = env.unseal_authenticated_command(&msg, &ctx)?;
                let premature_owner_end = prev.phase == "receiving"
                    && msg.peer == prev.owner_peer
                    && msg.generation == prev.owner_gen
                    && prev.staged == 0;
                if premature_owner_end {
                    verify_premature_owner_end_probe(msg.generation, &slice)
                        .map_err(|e| format!("{ctx}: {e}"))?;
                } else {
                    let reply = env
                        .device
                        .on_request_with_sink(msg.generation, &slice, |_, _| {})
                        .map_err(|e| format!("{ctx}: SharedDevice end_reject error: {e:?}"))?;
                    let expected = [wire::RESP_NACK as u8, wire::CMD_DIRECT_WRITE_END as u8];
                    if reply.response() != expected || reply.abort_pending || reply.refresh_pending
                    {
                        return Err(format!(
                            "{ctx}: end_reject mismatch reply={:?} abort={} refresh={}",
                            reply.response(),
                            reply.abort_pending,
                            reply.refresh_pending
                        ));
                    }
                }
            }
            "commit" => {
                let owner = prev.owner_gen;
                let reply = env
                    .device
                    .complete_refresh(owner, true)
                    .map_err(|e| format!("{ctx}: complete_refresh(true) error: {e:?}"))?;
                let expected = [
                    wire::RESP_ACK as u8,
                    wire::RESP_DIRECT_WRITE_REFRESH_SUCCESS as u8,
                ];
                if reply.response() != expected {
                    return Err(format!(
                        "{ctx}: commit reply {:?} != expected {:?}",
                        reply.response(),
                        expected
                    ));
                }
                env.committed = env.staging;
                env.staging = [0u8; 6];
                env.staged_len = 0;
                env.owner_gen = None;
                env.refresh_in_progress = false;
            }
            "refresh_fail" => {
                let owner = prev.owner_gen;
                let reply = env
                    .device
                    .complete_refresh(owner, false)
                    .map_err(|e| format!("{ctx}: complete_refresh(false) error: {e:?}"))?;
                let expected = [
                    wire::RESP_ACK as u8,
                    wire::RESP_DIRECT_WRITE_REFRESH_TIMEOUT as u8,
                ];
                if reply.response() != expected {
                    return Err(format!(
                        "{ctx}: refresh_fail reply {:?} != expected {:?}",
                        reply.response(),
                        expected
                    ));
                }
                env.staging = [0u8; 6];
                env.staged_len = 0;
                env.owner_gen = None;
                env.refresh_in_progress = false;
            }
            "disconnect_abort" | "disconnect_idle" => {
                let peer = if prev.conn_a && !curr.conn_a {
                    PEER_A
                } else if prev.conn_b && !curr.conn_b {
                    PEER_B
                } else {
                    return Err(format!("{ctx}: could not determine disconnected peer"));
                };
                let idx = peer_index(peer);
                let old_gen = prev.cur_gen(peer);
                env.peers[idx].sec.on_disconnect();
                env.peers[idx].cli_session = None;
                let aborted = env.device.disconnect(old_gen);
                let expected_abort = ev == "disconnect_abort";
                if aborted != expected_abort {
                    return Err(format!(
                        "{ctx}: disconnect(gen={old_gen}) returned aborted={aborted}, expected {expected_abort}"
                    ));
                }
                if aborted {
                    env.owner_gen = None;
                    env.staging = [0u8; 6];
                    env.staged_len = 0;
                    env.refresh_in_progress = false;
                }
            }
            "reconnect" => {
                let peer = if !prev.conn_a && curr.conn_a {
                    PEER_A
                } else if !prev.conn_b && curr.conn_b {
                    PEER_B
                } else {
                    return Err(format!("{ctx}: could not determine reconnected peer"));
                };
                let new_gen = env
                    .device
                    .connect()
                    .map_err(|e| format!("{ctx}: SharedDevice::connect() failed: {e:?}"))?;
                let expected_gen = curr.cur_gen(peer);
                if new_gen != expected_gen {
                    return Err(format!(
                        "{ctx}: reconnect gen={new_gen} != model gen={expected_gen}"
                    ));
                }
            }
            "tick" => {
                if curr.clock != prev.clock + 1 {
                    return Err(format!(
                        "{ctx}: tick clock {} -> {} not monotonic +1",
                        prev.clock, curr.clock
                    ));
                }
                env.now_ms += TICK_STEP_MS;
            }
            "timeout_abort" => {
                if prev.clock < prev.deadline {
                    return Err(format!(
                        "{ctx}: timeout_abort before deadline (clock={} < deadline={})",
                        prev.clock, prev.deadline
                    ));
                }
                let owner = prev.owner_gen;
                let expired = env.device.expire_inactive_upload(owner);
                if !expired {
                    return Err(format!(
                        "{ctx}: expire_inactive_upload(gen={owner}) returned false"
                    ));
                }
                env.owner_gen = None;
                env.staging = [0u8; 6];
                env.staged_len = 0;
                env.refresh_in_progress = false;
            }
            other => {
                return Err(format!("{ctx}: unhandled Quint event {other:?}"));
            }
        }

        env.verify_state(curr, &ctx)?;
    }

    Ok(())
}

// ---- Test entry points ----

#[test]
fn od102_replay_all_6_quint_observation_witnesses() {
    let Some((witnesses_dir, _)) = ensure_quint_fixtures() else {
        return;
    };
    for witness in OBSERVATIONS {
        let path = witnesses_dir.join(format!("{witness}.itf.json"));
        let states = parse_itf_trace(&path);
        assert!(
            states
                .last()
                .is_some_and(|st| st.matches_observation(witness)),
            "witness {witness} final state does not satisfy its observation predicate"
        );
        replay_trace(witness, &states)
            .unwrap_or_else(|err| panic!("OD-102 Quint observation witness failed: {err}"));
    }
}

#[test]
fn od102_replay_250_seeded_quint_itf_traces() {
    let Some((_, traces_dir)) = ensure_quint_fixtures() else {
        return;
    };
    let mut replayed = 0usize;
    let mut total_steps = 0usize;
    for i in 0..EXPECTED_TRACE_COUNT {
        let name = format!("trace_{i}");
        let path = traces_dir.join(format!("{name}.itf.json"));
        let states = parse_itf_trace(&path);
        total_steps += states.len();
        replay_trace(&name, &states)
            .unwrap_or_else(|err| panic!("OD-102 Quint 250-trace replay failed: {err}"));
        replayed += 1;
    }
    assert_eq!(replayed, EXPECTED_TRACE_COUNT);
    assert!(total_steps >= EXPECTED_TRACE_COUNT * 2);
}

#[test]
fn od102_replay_sensitivity_detects_corrupted_witness() {
    let Some((witnesses_dir, _)) = ensure_quint_fixtures() else {
        return;
    };
    let path = witnesses_dir.join("TakeoverAfterDisconnect.itf.json");
    let mut states = parse_itf_trace(&path);
    let last = states
        .last_mut()
        .expect("TakeoverAfterDisconnect must be non-empty");
    // Corrupt the expected committed image from IMG_B to IMG_A -> replay MUST fail.
    assert_eq!(last.committed, IMG_B);
    last.committed = IMG_A;

    let err = replay_trace("TakeoverAfterDisconnect-mutated", &states)
        .expect_err("corrupted witness must be rejected by replay");
    assert!(err.contains("seed=42"), "missing seed in error: {err}");
    assert!(
        err.contains("trace=TakeoverAfterDisconnect-mutated"),
        "missing trace name in error: {err}"
    );
    assert!(
        err.contains("committed="),
        "missing committed mismatch diagnostic: {err}"
    );
}
