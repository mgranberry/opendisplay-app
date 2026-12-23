//! OD-23 / OD-175: Replay Quint ITF traces (`specs/opendisplay.qnt`) directly against
//! the surviving sans-IO Rust state machines:
//! - `od_proto::image_upload::ImageUpload` + `od_proto::direct_receiver::DirectReceiver`
//! - `od_proto::pipe_sender::PipeSender` + `od_proto::pipe_receiver::PipeReceiver`
//! - `od_device::security::v1::DeviceAuthSession` + `od_crypto_rust::handshake::V1AuthClient`
//!
//! Generates (and caches by spec SHA-256 digest under `target/od23-itf/` or
//! `OD23_ITF_CACHE_DIR`) using a local `quint` binary on `PATH` or pinned
//! `@informalsystems/quint@0.35.0` via `npx`:
//! 1. All 12 named observation witnesses (`Loss`, `Retry`, `Reordered`, `FutureAck`,
//!    `StaleEtag`, `Expired`, `DeniedEnd`, `LockedCommit`, `Recovered`, `PipeEnd`,
//!    `LegacyFF`, `Legacy70`).
//! 2. 500 seeded simulation traces (`seed = 42`, `--max-steps=35`, `--n-traces=500`).
//!
//! Offline / CI behavior:
//! - If valid pre-cached traces exist under `OD23_ITF_CACHE_DIR` (or `target/od23-itf/`),
//!   they are replayed directly with zero external process calls.
//! - Otherwise, a local `quint` binary is preferred over `npx` so offline environments with
//!   Quint installed work without npm access.
//! - If neither pre-cached traces nor a runnable Quint binary is available (e.g. offline CI
//!   without Node), the tests skip cleanly with a diagnostic note unless `OD23_REQUIRE_QUINT=1`
//!   is set.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use od_crypto_rust::handshake::V1AuthClient;
use od_crypto_rust::{RandomSource, RustCryptoBackend};
use od_device::security::v1::{AuthStepOutcome, DeviceAuthSession, DeviceSecurityConfig};
use od_proto::direct::{DirectSecurity, TransferCapabilities};
use od_proto::direct_receiver::{
    DirectInflater, DirectReceiveEvent, DirectReceiver, DirectReceiverConfig, InflateError,
    NoInflater,
};
use od_proto::generated::wire_constants as wire;
use od_proto::image_upload::{
    ImageUpload, ImageUploadContext, ImageUploadRequest, UploadPoll, UploadSource,
    UploadSourceError,
};
use od_proto::pipe::{
    PipeDisposition, PipeError, PipeEvent, PipePartial, PipeRefreshMode, PipeStartConfig,
    PipeStartNack,
};
use od_proto::pipe_receiver::{PipeReceivePhase, PipeReceiver, PipeReceiverConfig};
use od_proto::pipe_sender::{
    PipePayloadSource, PipeSendStep, PipeSender, PipeSenderError, PipeSourceError, PullChunk,
};
use od_proto::response::ResponseEncoder;
use od_proto::sack::FrameIndex;
use od_proto::upload_policy::{CompressionPolicy, UpdateKind, UploadBaseline, UploadEncoding};
use serde_json::Value;
use sha2::{Digest, Sha256};

const QUINT_PKG: &str = "@informalsystems/quint@0.35.0";
const SEED: u64 = 42;
const EXPECTED_TRACE_COUNT: usize = 500;
const MODEL_FIRST: u32 = 255;
const MODEL_LAST: u32 = 256;
const MODEL_SOURCE: [u8; 2] = [17, 91];
const AUTH_TIMEOUT_S: u16 = 60;
const AUTH_KEY: [u8; 16] = [
    0x10, 0x21, 0x32, 0x43, 0x54, 0x65, 0x76, 0x87, 0x98, 0xA9, 0xBA, 0xCB, 0xDC, 0xED, 0xFE, 0x0F,
];

const OBSERVATIONS: [&str; 12] = [
    "Loss",
    "Retry",
    "Reordered",
    "FutureAck",
    "StaleEtag",
    "Expired",
    "DeniedEnd",
    "LockedCommit",
    "Recovered",
    "PipeEnd",
    "LegacyFF",
    "Legacy70",
];

// ---- ITF JSON parsing ----

#[derive(Clone, Debug, PartialEq, Eq)]
struct ModelPacket {
    seq: i64,
    byte: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ModelAck {
    highest: i64,
    bits: BTreeSet<u32>,
    origin: i64,
}

#[derive(Clone, Debug)]
struct ModelState {
    index: usize,
    phase: String,
    event: String,
    locked: bool,
    challenge: i64,
    verified: i64,
    client: u8,
    device: u8,
    next: u32,
    base: u32,
    cursor: usize,
    raw: Vec<u8>,
    expired: bool,
    delivered_ack: ModelAck,
    selected: ModelPacket,
    received: Vec<i64>,
    acked: BTreeSet<u32>,
    bad_ack: bool,
    etag: u32,
    old_etag: u32,
    partial: bool,
    retry: u32,
    refusal: Vec<u8>,
    reply: Vec<u8>,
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

fn parse_u8_list(v: &Value) -> Vec<u8> {
    v.as_array()
        .expect("expected list")
        .iter()
        .map(|item| u8::try_from(parse_bigint(item)).expect("u8 item"))
        .collect()
}

fn parse_packet(v: &Value) -> ModelPacket {
    ModelPacket {
        seq: parse_bigint(&v["seq"]),
        byte: parse_bigint(&v["byte"]),
    }
}

fn parse_ack(v: &Value) -> ModelAck {
    let bits = parse_set(&v["bits"])
        .iter()
        .map(|b| u32::try_from(parse_bigint(b)).expect("bit index"))
        .collect();
    ModelAck {
        highest: parse_bigint(&v["highest"]),
        bits,
        origin: parse_bigint(&v["origin"]),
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
            ModelState {
                index: st["#meta"]["index"]
                    .as_u64()
                    .map(|n| n as usize)
                    .unwrap_or(idx),
                phase: s["phase"].as_str().expect("phase").to_owned(),
                event: s["event"].as_str().expect("event").to_owned(),
                locked: s["locked"].as_bool().expect("locked"),
                challenge: parse_bigint(&s["challenge"]),
                verified: parse_bigint(&s["verified"]),
                client: u8::try_from(parse_bigint(&s["client"])).expect("client"),
                device: u8::try_from(parse_bigint(&s["device"])).expect("device"),
                next: u32::try_from(parse_bigint(&s["next"])).expect("next"),
                base: u32::try_from(parse_bigint(&s["base"])).expect("base"),
                cursor: usize::try_from(parse_bigint(&s["cursor"])).expect("cursor"),
                raw: parse_u8_list(&s["raw"]),
                expired: s["expired"].as_bool().expect("expired"),
                delivered_ack: parse_ack(&s["deliveredAck"]),
                selected: parse_packet(&s["selected"]),
                received: s["received"]
                    .as_array()
                    .expect("received")
                    .iter()
                    .map(parse_bigint)
                    .collect(),
                acked: parse_set(&s["acked"])
                    .iter()
                    .map(|x| u32::try_from(parse_bigint(x)).expect("acked index"))
                    .collect(),
                bad_ack: s["badAck"].as_bool().expect("badAck"),
                etag: u32::try_from(parse_bigint(&s["etag"])).expect("etag"),
                old_etag: u32::try_from(parse_bigint(&s["oldEtag"])).expect("oldEtag"),
                partial: s["partial"].as_bool().expect("partial"),
                retry: u32::try_from(parse_bigint(&s["retry"])).expect("retry"),
                refusal: parse_u8_list(&s["refusal"]),
                reply: parse_u8_list(&s["reply"]),
            }
        })
        .collect()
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
    for rel in ["specs/opendisplay.qnt", "specs/generated_constants.qnt"] {
        let bytes = fs::read(root.join(rel)).unwrap_or_else(|e| panic!("read {rel}: {e}"));
        hasher.update(bytes);
    }
    hasher.update(SEED.to_le_bytes());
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
    fn command(&self, root: &Path) -> Command {
        let mut cmd = match self {
            Self::LocalBinary => Command::new("quint"),
            Self::Npx => {
                let mut c = Command::new("npx");
                c.args(["--yes", "--package", QUINT_PKG, "quint"]);
                c
            }
        };
        cmd.current_dir(root);
        cmd
    }
}

enum FixtureState {
    Ready(PathBuf, PathBuf),
    Unavailable(String),
}

fn require_quint() -> bool {
    matches!(
        std::env::var("OD23_REQUIRE_QUINT").as_deref(),
        Ok("1") | Ok("true") | Ok("TRUE") | Ok("yes")
    )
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
        let base_dir = std::env::var_os("OD23_ITF_CACHE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| root.join("target/od23-itf"));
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
                        "OD23_REQUIRE_QUINT is set, cache {} is missing/stale, and Quint is unavailable: {reason}",
                        base_dir.display()
                    );
                }
                return FixtureState::Unavailable(reason);
            }
        };

        let _ = fs::remove_dir_all(&base_dir);
        fs::create_dir_all(&witnesses_dir).expect("create witnesses dir");
        fs::create_dir_all(&traces_dir).expect("create traces dir");

        let spec = root.join("specs/opendisplay.qnt");

        for witness in OBSERVATIONS {
            let out_file = witnesses_dir.join(format!("{witness}.itf.json"));
            let status = runner
                .command(&root)
                .args([
                    "run",
                    spec.to_str().expect("utf8 spec path"),
                    "--backend=typescript",
                    &format!("--seed={SEED}"),
                    "--max-steps=35",
                    "--max-samples=10000",
                    &format!("--observation={witness}"),
                    &format!("--out-itf={}", out_file.to_str().expect("utf8 out path")),
                ])
                .output()
                .expect("invoke quint for observation witness");
            assert!(
                status.status.success(),
                "quint witness {witness} failed: {}",
                String::from_utf8_lossy(&status.stderr)
            );
            assert!(
                out_file.exists(),
                "quint did not write witness file {}",
                out_file.display()
            );
        }

        let pattern = traces_dir.join("trace_{seq}.itf.json");
        let output = runner
            .command(&root)
            .args([
                "run",
                spec.to_str().expect("utf8 spec path"),
                "--backend=typescript",
                &format!("--seed={SEED}"),
                "--max-steps=35",
                &format!("--max-samples={EXPECTED_TRACE_COUNT}"),
                &format!("--n-traces={EXPECTED_TRACE_COUNT}"),
                &format!("--out-itf={}", pattern.to_str().expect("utf8 pattern")),
            ])
            .output()
            .expect("invoke quint for 500 traces");
        assert!(
            output.status.success(),
            "quint 500-trace generation failed: {}",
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
            // SAFETY-free: return a static reference via a second OnceLock initialized on Ready.
            static READY_PATHS: OnceLock<(PathBuf, PathBuf)> = OnceLock::new();
            Some(READY_PATHS.get_or_init(|| (w.clone(), t.clone())))
        }
        FixtureState::Unavailable(reason) => {
            eprintln!(
                "note: skipping OD-23 Quint ITF replay ({reason}); install `quint`, pre-populate target/od23-itf, or set OD23_ITF_CACHE_DIR (set OD23_REQUIRE_QUINT=1 to fail hard)"
            );
            None
        }
    }
}

// ---- Production adapter helpers ----

struct SeqRng(u8);
impl RandomSource for SeqRng {
    type Error = core::convert::Infallible;

    fn fill_random(&mut self, dest: &mut [u8]) -> Result<(), Self::Error> {
        for b in dest {
            *b = self.0;
            self.0 = self.0.wrapping_add(1);
        }
        Ok(())
    }
}

/// Identity inflater used when `partial == false` so uncompressed 1-byte Pipe frames
/// exercise explicit `CMD_PIPE_WRITE_END` (`0x0082`) + `0x0073` refresh without zlib framing.
#[derive(Default)]
struct IdentityInflater {
    active: bool,
    emitted: u32,
}

impl DirectInflater for IdentityInflater {
    fn begin(&mut self, _expected_output: u32) -> Result<(), InflateError> {
        self.active = true;
        self.emitted = 0;
        Ok(())
    }

    fn push(
        &mut self,
        input: &[u8],
        on_output: &mut dyn FnMut(&[u8]) -> Result<(), InflateError>,
    ) -> Result<u32, InflateError> {
        if !self.active {
            return Err(InflateError::CorruptStream);
        }
        on_output(input)?;
        let n = input.len() as u32;
        self.emitted += n;
        Ok(n)
    }

    fn finish(
        &mut self,
        _on_output: &mut dyn FnMut(&[u8]) -> Result<(), InflateError>,
    ) -> Result<u32, InflateError> {
        self.active = false;
        Ok(0)
    }

    fn reset(&mut self) {
        self.active = false;
        self.emitted = 0;
    }
}

/// 257-byte Pipe payload source: 255 retired prefix bytes (`0..255`) followed by `[17, 91]`.
struct RolloverPipeSource {
    data: Vec<u8>,
    cursor: usize,
    window: u8,
}

impl RolloverPipeSource {
    fn new(window: u8) -> Self {
        let mut data = vec![0xA5u8; MODEL_FIRST as usize];
        data.extend_from_slice(&MODEL_SOURCE);
        Self {
            data,
            cursor: 0,
            window,
        }
    }
}

impl PipePayloadSource for RolloverPipeSource {
    type Error = core::convert::Infallible;

    fn replay_capacity_frames(&self) -> u8 {
        self.window
    }

    fn pull_next(
        &mut self,
        idx: FrameIndex,
        payload_cap: usize,
        out: &mut [u8],
    ) -> Result<PullChunk, PipeSourceError<Self::Error>> {
        let pos = idx.logical() as usize;
        if pos >= self.data.len() {
            return Ok(PullChunk::Eof);
        }
        assert!(payload_cap >= 1 && !out.is_empty());
        out[0] = self.data[pos];
        self.cursor = pos + 1;
        Ok(PullChunk::Chunk {
            len: 1,
            final_chunk: self.cursor >= self.data.len(),
        })
    }

    fn read_retained(
        &mut self,
        idx: FrameIndex,
        out: &mut [u8],
    ) -> Result<usize, PipeSourceError<Self::Error>> {
        let pos = idx.logical() as usize;
        out[0] = self.data[pos];
        Ok(1)
    }

    fn release_below(&mut self, _safe_bound: FrameIndex) {}
}

/// 2-byte Direct dual source (`[17, 91]` raw + synthetic compressed bytes) tracking cursor rewind.
struct DirectDualSource {
    raw: [u8; 2],
    comp: [u8; 2],
    enc: UploadEncoding,
    cursor: usize,
}

impl DirectDualSource {
    fn new() -> Self {
        Self {
            raw: MODEL_SOURCE,
            comp: [0x78, 0x9C],
            enc: UploadEncoding::Compressed,
            cursor: 0,
        }
    }
}

impl UploadSource for DirectDualSource {
    type Error = core::convert::Infallible;

    fn has_encoding(&self, _encoding: UploadEncoding) -> bool {
        true
    }

    fn declared_len(&self, _encoding: UploadEncoding) -> Option<u32> {
        Some(2)
    }

    fn replay_capacity_frames(&self) -> u8 {
        1
    }

    fn select_encoding(
        &mut self,
        encoding: UploadEncoding,
    ) -> Result<(), UploadSourceError<Self::Error>> {
        self.enc = encoding;
        self.cursor = 0;
        Ok(())
    }

    fn restart_raw_fallback(&mut self) -> Result<(), UploadSourceError<Self::Error>> {
        self.enc = UploadEncoding::Uncompressed;
        self.cursor = 0;
        Ok(())
    }

    fn pull_direct_chunk(
        &mut self,
        max_len: usize,
        out: &mut [u8],
    ) -> Result<PullChunk, UploadSourceError<Self::Error>> {
        if self.cursor >= 2 {
            return Ok(PullChunk::Eof);
        }
        assert!(max_len >= 1 && !out.is_empty());
        let src = match self.enc {
            UploadEncoding::Uncompressed => &self.raw,
            UploadEncoding::Compressed => &self.comp,
        };
        out[0] = src[self.cursor];
        self.cursor += 1;
        Ok(PullChunk::Chunk {
            len: 1,
            final_chunk: self.cursor >= 2,
        })
    }

    fn pipe_pull_next(
        &mut self,
        _idx: FrameIndex,
        payload_cap: usize,
        out: &mut [u8],
    ) -> Result<PullChunk, UploadSourceError<Self::Error>> {
        self.pull_direct_chunk(payload_cap, out)
    }

    fn pipe_read_retained(
        &mut self,
        idx: FrameIndex,
        out: &mut [u8],
    ) -> Result<usize, UploadSourceError<Self::Error>> {
        out[0] = self.raw[idx.logical() as usize];
        Ok(1)
    }

    fn pipe_release_below(&mut self, _safe_bound: FrameIndex) {}
}

// ---- Replay Engine ----

fn replay_trace(trace_name: &str, states: &[ModelState]) -> Result<(), String> {
    assert!(!states.is_empty(), "{trace_name}: empty trace");
    let init = &states[0];
    let ctx_err = |step: usize, event: &str, msg: String| -> String {
        format!("seed={SEED} trace={trace_name} step={step} event={event:?}: {msg}")
    };

    // 1. Auth session (real DeviceAuthSession + V1AuthClient).
    let sec_cfg = DeviceSecurityConfig {
        encryption_enabled: init.locked,
        encryption_key: AUTH_KEY,
        session_timeout_seconds: AUTH_TIMEOUT_S,
        flags: 0,
        reset_pin: 0,
    };
    let mut auth_dev = DeviceAuthSession::new(sec_cfg);
    let mut dev_backend: RustCryptoBackend<SeqRng, 4> = RustCryptoBackend::new(SeqRng(0x30));
    let mut cli_backend: RustCryptoBackend<SeqRng, 4> = RustCryptoBackend::new(SeqRng(0x80));
    let mut now_ms: u64 = 1_000;
    let mut last_challenge_reply: Option<Vec<u8>> = None;

    // 2. Pipe peer state (created on `startPipe`).
    let mut pipe_tx: Option<PipeSender> = None;
    let mut pipe_src: Option<RolloverPipeSource> = None;
    let mut pipe_rx: Option<PipeReceiver> = None;
    let mut pipe_inflater = IdentityInflater::default();
    let mut pipe_reorder = [0u8; 32];
    let mut pipe_delivered: [Option<u8>; 2] = [None, None];
    let mut pipe_wire_frames: BTreeMap<u8, Vec<u8>> = BTreeMap::new();
    let mut queued_fast_retries: usize = 0;
    let mut current_device_etag: u32 = init.etag;

    // 3. Direct upload state (created on `compressed direct start`).
    let mut direct_upload: Option<ImageUpload> = None;
    let mut direct_src: Option<DirectDualSource> = None;
    let mut direct_rx: Option<DirectReceiver> = None;
    let mut direct_delivered: Vec<u8> = Vec::new();

    for i in 1..states.len() {
        let prev = &states[i - 1];
        let curr = &states[i];

        // Stuttering step (Quint `s' = s`).
        if curr.event == prev.event
            && curr.phase == prev.phase
            && curr.next == prev.next
            && curr.base == prev.base
            && curr.cursor == prev.cursor
            && curr.retry == prev.retry
            && curr.verified == prev.verified
            && curr.challenge == prev.challenge
            && curr.expired == prev.expired
            && curr.etag == prev.etag
            && curr.received == prev.received
            && curr.raw == prev.raw
            && curr.acked == prev.acked
        {
            continue;
        }

        let step = curr.index;
        let ev = curr.event.as_str();
        if curr.bad_ack {
            return Err(ctx_err(
                step,
                ev,
                "model invariant badAck became true".into(),
            ));
        }

        match ev {
            "challenge" => {
                let mut req = [0u8; 4];
                let req_len = V1AuthClient::encode_challenge_request(&mut req).unwrap();
                let mut chal = [0u8; 32];
                match auth_dev.handle_authenticate_with_engine(
                    &mut dev_backend,
                    &od_crypto_rust::SoftwareAes128,
                    &req[2..req_len],
                    now_ms,
                    &mut chal,
                ) {
                    Ok(AuthStepOutcome::ChallengeIssued(n)) => {
                        last_challenge_reply = Some(chal[..n].to_vec());
                    }
                    other => {
                        return Err(ctx_err(
                            step,
                            ev,
                            format!("expected ChallengeIssued, got {other:?}"),
                        ));
                    }
                }
            }
            "bad proof" => {
                let Some(chal) = last_challenge_reply.as_ref() else {
                    return Err(ctx_err(
                        step,
                        ev,
                        "missing challenge before bad proof".into(),
                    ));
                };
                let mut bad_cli = V1AuthClient::new([0xFFu8; 16]);
                let mut proof = [0u8; 40];
                let proof_len = bad_cli
                    .handle_challenge(&mut cli_backend, chal, &mut proof)
                    .unwrap();
                let mut out = [0u8; 32];
                match auth_dev.handle_authenticate_with_engine(
                    &mut dev_backend,
                    &od_crypto_rust::SoftwareAes128,
                    &proof[2..proof_len],
                    now_ms + 10,
                    &mut out,
                ) {
                    Ok(AuthStepOutcome::Rejected(_)) => {
                        // Re-issue challenge so a subsequent valid proof in the same trace works.
                        let mut c_out = [0u8; 32];
                        if let Ok(AuthStepOutcome::ChallengeIssued(n)) = auth_dev
                            .handle_authenticate_with_engine(
                                &mut dev_backend,
                                &od_crypto_rust::SoftwareAes128,
                                &[],
                                now_ms + 20,
                                &mut c_out,
                            )
                        {
                            last_challenge_reply = Some(c_out[..n].to_vec());
                        }
                    }
                    other => {
                        return Err(ctx_err(
                            step,
                            ev,
                            format!("expected Rejected for bad proof, got {other:?}"),
                        ));
                    }
                }
                now_ms += 30;
            }
            "verified" => {
                if last_challenge_reply.is_none() {
                    let mut c_out = [0u8; 32];
                    if let Ok(AuthStepOutcome::ChallengeIssued(n)) = auth_dev
                        .handle_authenticate_with_engine(
                            &mut dev_backend,
                            &od_crypto_rust::SoftwareAes128,
                            &[],
                            now_ms,
                            &mut c_out,
                        )
                    {
                        last_challenge_reply = Some(c_out[..n].to_vec());
                    }
                }
                let chal = last_challenge_reply.as_ref().unwrap();
                let mut cli = V1AuthClient::new(AUTH_KEY);
                let mut proof = [0u8; 40];
                let proof_len = cli
                    .handle_challenge(&mut cli_backend, chal, &mut proof)
                    .unwrap();
                let mut out = [0u8; 32];
                match auth_dev.handle_authenticate_with_engine(
                    &mut dev_backend,
                    &od_crypto_rust::SoftwareAes128,
                    &proof[2..proof_len],
                    now_ms + 10,
                    &mut out,
                ) {
                    Ok(AuthStepOutcome::Authenticated { .. }) => {}
                    other => {
                        return Err(ctx_err(
                            step,
                            ev,
                            format!("expected Authenticated, got {other:?}"),
                        ));
                    }
                }
                now_ms += 20;
            }
            "other writer" => {
                current_device_etag = curr.etag;
            }
            "stale etag" | "pipe start" => {
                // Verify auth gate allows START.
                let mut gate_out = [0u8; 3];
                let probe_start = [0x00u8, wire::CMD_PIPE_WRITE_START as u8, 0, 0];
                if let Some(n) = auth_dev.check_frame_plaintext(&probe_start, now_ms, &mut gate_out)
                {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!(
                            "unexpected auth rejection on authorized pipe start: {:02x?}",
                            &gate_out[..n]
                        ),
                    ));
                }

                // Partial uses 257-byte panel rect? Note: PipePartial checks w*h*2/8 == total_size;
                // use 1-bpp partial rect when `partial == true` with 256-byte prefix + 2 bytes?
                // Wait: 257 is odd, so for `partial == true` we use `total_size = 258` (w=8, h=129 => 258 B)
                // and for `partial == false` we use `total_size = 257` with compressed flag + IdentityInflater.
                let (flags, partial_cfg, total_size, panel_h) = if curr.partial {
                    (
                        wire::PIPE_FLAG_PARTIAL as u8,
                        Some(PipePartial {
                            old_etag: curr.old_etag,
                            x: 0,
                            y: 0,
                            w: 8,
                            h: 129, // 8/8 * 129 * 2 = 258 bytes (255 prefix + 2 model bytes + 1 padding)
                        }),
                        258u32,
                        256u16,
                    )
                } else {
                    (wire::PIPE_FLAG_COMPRESSED as u8, None, 257u32, 256u16)
                };

                let rx_cfg = PipeReceiverConfig {
                    panel_width: 64,
                    panel_height: panel_h,
                    expected_frame_bytes: total_size,
                    max_window: curr.device,
                    max_ack_every: 1,
                    max_frame: 4, // 3-byte header + 1-byte payload!
                    supports_selective_repeat: true,
                    supports_compression: true,
                    supports_partial: true,
                    is_1bpp: true,
                    initial_etag: Some(current_device_etag),
                };
                let mut rx = PipeReceiver::new(rx_cfg).expect("valid PipeReceiverConfig");
                let start_cfg = PipeStartConfig {
                    flags,
                    req_window: curr.client,
                    req_ack_every: 1,
                    client_max_frame: 4,
                    total_size,
                    partial: partial_cfg,
                };
                let mut tx = PipeSender::new_pipe(
                    start_cfg,
                    if curr.partial {
                        PipeRefreshMode::Partial
                    } else {
                        PipeRefreshMode::Full
                    },
                    Some(0x0000_0099),
                    curr.client,
                );
                let mut src = RolloverPipeSource::new(curr.client.min(curr.device));
                if curr.partial {
                    src.data.push(0x00); // 258th byte for even 2-plane partial size
                }

                // Emit START frame.
                let mut start_wire = [0u8; 32];
                let poll = tx.poll_tx(&mut src, &mut start_wire).expect("poll START");
                let PipeSendStep::TransmitStart { tx_id, len, .. } = poll.step else {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!("expected TransmitStart, got {:?}", poll.step),
                    ));
                };
                assert!(tx.on_tx_completed_with_source(tx_id, &mut src).matched);

                let mut start_reply = [0u8; 16];
                let rx_out = rx
                    .handle_frame(
                        &start_wire[..len],
                        &mut pipe_inflater,
                        &mut pipe_reorder,
                        &mut start_reply,
                        |_, _| -> Result<(), ()> { Ok(()) },
                    )
                    .expect("rx handle START");

                if ev == "stale etag" {
                    let actual_reply = &start_reply[..rx_out.reply_len];
                    if actual_reply.len() < curr.reply.len()
                        || &actual_reply[..curr.reply.len()] != curr.reply.as_slice()
                    {
                        return Err(ctx_err(
                            step,
                            ev,
                            format!(
                                "stale etag reply mismatch: expected prefix {:?}, got {:?}",
                                curr.reply, actual_reply
                            ),
                        ));
                    }
                    let tx_res = tx.on_frame(actual_reply, &mut src);
                    if !matches!(
                        tx_res,
                        Err(PipeSenderError::Pipe(PipeError::StartRejected(
                            PipeStartNack::EtagMismatch,
                            PipeDisposition::Replan
                        )))
                    ) {
                        return Err(ctx_err(
                            step,
                            ev,
                            format!("expected StartRejected(EtagMismatch, Replan), got {tx_res:?}"),
                        ));
                    }
                } else {
                    let (PipeEvent::Negotiated(neg), _) = tx
                        .on_frame(&start_reply[..rx_out.reply_len], &mut src)
                        .map_err(|e| ctx_err(step, ev, format!("START ACK failed: {e:?}")))?
                    else {
                        return Err(ctx_err(step, ev, "expected Negotiated".into()));
                    };
                    let expected_win = curr.client.min(curr.device);
                    if neg.effective_window != expected_win {
                        return Err(ctx_err(
                            step,
                            ev,
                            format!(
                                "window mismatch: expected {expected_win}, got {}",
                                neg.effective_window
                            ),
                        ));
                    }

                    // Advance 255 retired prefix frames (0..255) through real PipeSender <-> PipeReceiver!
                    let mut frame_buf = [0u8; 8];
                    let mut ack_buf = [0u8; 8];
                    for prefix_idx in 0..MODEL_FIRST {
                        let p = tx.poll_tx(&mut src, &mut frame_buf).expect("poll prefix");
                        let PipeSendStep::TransmitData {
                            tx_id, frame, len, ..
                        } = p.step
                        else {
                            return Err(ctx_err(
                                step,
                                ev,
                                format!("expected prefix DATA at {prefix_idx}"),
                            ));
                        };
                        assert_eq!(frame.logical(), prefix_idx);
                        assert!(tx.on_tx_completed_with_source(tx_id, &mut src).matched);
                        let r = rx
                            .handle_frame(
                                &frame_buf[..len],
                                &mut pipe_inflater,
                                &mut pipe_reorder,
                                &mut ack_buf,
                                |_, _| -> Result<(), ()> { Ok(()) },
                            )
                            .expect("rx prefix");
                        assert!(r.reply_len > 0);
                        tx.on_frame(&ack_buf[..r.reply_len], &mut src)
                            .expect("tx prefix SACK");
                    }
                    assert_eq!(tx.transfer().window_base().unwrap().logical(), MODEL_FIRST);
                    assert_eq!(rx.expected_seq(), MODEL_FIRST as u8);

                    pipe_tx = Some(tx);
                    pipe_src = Some(src);
                    pipe_rx = Some(rx);
                    pipe_delivered = [None, None];
                    pipe_wire_frames.clear();
                    queued_fast_retries = 0;
                }
            }
            "send" => {
                let tx = pipe_tx.as_mut().expect("pipe_tx active on send");
                let src = pipe_src.as_mut().expect("pipe_src active on send");
                let mut wire_buf = [0u8; 8];
                // Drain any SACK-triggered fast-retransmits that PipeSender prioritizes ahead of new sends.
                while queued_fast_retries > 0 {
                    let rp = tx.poll_tx(src, &mut wire_buf).map_err(|e| {
                        ctx_err(step, ev, format!("drain fast-retry failed: {e:?}"))
                    })?;
                    if let PipeSendStep::TransmitData {
                        tx_id,
                        frame,
                        len,
                        is_retry: true,
                    } = rp.step
                    {
                        assert!(tx.on_tx_completed_with_source(tx_id, src).matched);
                        pipe_wire_frames.insert(frame.sequence(), wire_buf[..len].to_vec());
                        queued_fast_retries -= 1;
                    } else {
                        queued_fast_retries = 0;
                        break;
                    }
                }
                let poll = tx
                    .poll_tx(src, &mut wire_buf)
                    .map_err(|e| ctx_err(step, ev, format!("poll_tx failed: {e:?}")))?;
                let PipeSendStep::TransmitData {
                    tx_id,
                    frame,
                    len,
                    is_retry,
                } = poll.step
                else {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!("expected TransmitData, got {:?}", poll.step),
                    ));
                };
                if is_retry {
                    return Err(ctx_err(step, ev, "unexpected retry during send".into()));
                }
                assert!(tx.on_tx_completed_with_source(tx_id, src).matched);
                let expected_seq = u8::try_from(curr.selected.seq).unwrap();
                let expected_byte = u8::try_from(curr.selected.byte).unwrap();
                if frame.sequence() != expected_seq || wire_buf[3] != expected_byte {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!(
                            "send mismatch: expected (seq={expected_seq}, byte={expected_byte}), got (seq={}, byte={})",
                            frame.sequence(),
                            wire_buf[3]
                        ),
                    ));
                }
                pipe_wire_frames.insert(expected_seq, wire_buf[..len].to_vec());
            }
            "drop data" => {
                // Network drop: frame is simply not delivered to PipeReceiver.
            }
            "retry" => {
                let tx = pipe_tx.as_mut().expect("pipe_tx active on retry");
                let src = pipe_src.as_mut().expect("pipe_src active on retry");
                if queued_fast_retries == 0 {
                    tx.on_ack_timeout::<core::convert::Infallible>(true)
                        .map_err(|e| ctx_err(step, ev, format!("on_ack_timeout failed: {e:?}")))?;
                }
                let mut wire_buf = [0u8; 8];
                let poll = tx
                    .poll_tx(src, &mut wire_buf)
                    .map_err(|e| ctx_err(step, ev, format!("retry poll_tx failed: {e:?}")))?;
                let PipeSendStep::TransmitData {
                    tx_id,
                    frame,
                    len,
                    is_retry,
                } = poll.step
                else {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!("expected retry TransmitData, got {:?}", poll.step),
                    ));
                };
                if !is_retry {
                    return Err(ctx_err(
                        step,
                        ev,
                        "expected is_retry=true on retry event".into(),
                    ));
                }
                queued_fast_retries = queued_fast_retries.saturating_sub(1);
                assert!(tx.on_tx_completed_with_source(tx_id, src).matched);
                pipe_wire_frames.insert(frame.sequence(), wire_buf[..len].to_vec());
            }
            "receive" => {
                let rx = pipe_rx.as_mut().expect("pipe_rx active on receive");
                let seq = u8::try_from(curr.selected.seq).unwrap();
                let byte = u8::try_from(curr.selected.byte).unwrap();
                let frame = pipe_wire_frames
                    .get(&seq)
                    .cloned()
                    .unwrap_or_else(|| vec![0x00, wire::CMD_PIPE_WRITE_DATA as u8, seq, byte]);
                let mut reply_buf = [0u8; 8];
                rx.handle_frame(
                    &frame,
                    &mut pipe_inflater,
                    &mut pipe_reorder,
                    &mut reply_buf,
                    |offset, chunk| -> Result<(), ()> {
                        if (MODEL_FIRST..=MODEL_LAST).contains(&offset) {
                            pipe_delivered[(offset - MODEL_FIRST) as usize] = Some(chunk[0]);
                        }
                        Ok(())
                    },
                )
                .map_err(|e| ctx_err(step, ev, format!("rx handle DATA failed: {e:?}")))?;

                // When both frames have been received in the model, verify byte-exact delivery!
                if curr.received[0] >= 0 && curr.received[1] >= 0 {
                    let expected = [Some(curr.received[0] as u8), Some(curr.received[1] as u8)];
                    if pipe_delivered != expected {
                        return Err(ctx_err(
                            step,
                            ev,
                            format!("delivered bytes mismatch: expected {expected:?}, got {pipe_delivered:?}"),
                        ));
                    }
                }
            }
            "notification"
            | "reordered notification"
            | "stale notification"
            | "future notification" => {
                let tx = pipe_tx.as_mut().expect("pipe_tx active on notification");
                let src = pipe_src.as_mut().expect("pipe_src active on notification");
                let ack = &curr.delivered_ack;
                let highest = u8::try_from(ack.highest).expect("ack highest u8");
                let mut mask: u32 = 0;
                for &bit in &ack.bits {
                    mask |= 1u32 << bit;
                }
                let mut sack_wire = [0u8; 8];
                let sack_len = ResponseEncoder::encode_pipe_data_ack(highest, mask, &mut sack_wire)
                    .expect("encode SACK");
                let (PipeEvent::Acked(update), _) = tx
                    .on_frame(&sack_wire[..sack_len], src)
                    .map_err(|e| ctx_err(step, ev, format!("tx on_frame SACK failed: {e:?}")))?
                else {
                    return Err(ctx_err(step, ev, "expected PipeEvent::Acked".into()));
                };
                queued_fast_retries = tx.pending_retries();
                if ev == "future notification" && update.newly_acked != 0 {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!(
                            "future notification must not ACK frames, got newly_acked={}",
                            update.newly_acked
                        ),
                    ));
                }
                if update.window_base.logical() != curr.base {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!(
                            "SACK base mismatch: model base={}, rust window_base={}",
                            curr.base,
                            update.window_base.logical()
                        ),
                    ));
                }
            }
            "auth expired" => {
                // Advance device clock past session timeout -> verify auth gate emits [0x00, 0x81, 0xFE].
                now_ms += u64::from(AUTH_TIMEOUT_S) * 1_000 + 1;
                let probe_data = [0x00u8, wire::CMD_PIPE_WRITE_DATA as u8, 0, 0];
                let mut gate_out = [0u8; 3];
                let Some(n) = auth_dev.check_frame_plaintext(&probe_data, now_ms, &mut gate_out)
                else {
                    return Err(ctx_err(
                        step,
                        ev,
                        "expected AuthRequired after timeout".into(),
                    ));
                };
                if &gate_out[..n] != curr.reply.as_slice() {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!(
                            "auth expired reply mismatch: expected {:?}, got {:?}",
                            curr.reply,
                            &gate_out[..n]
                        ),
                    ));
                }
                if let (Some(tx), Some(src)) = (pipe_tx.as_mut(), pipe_src.as_mut()) {
                    let res = tx.on_frame(&gate_out[..n], src);
                    if !matches!(res, Err(PipeSenderError::Pipe(PipeError::AuthRequired))) {
                        return Err(ctx_err(
                            step,
                            ev,
                            format!("expected PipeError::AuthRequired, got {res:?}"),
                        ));
                    }
                }
                last_challenge_reply = None;
            }
            "tag commit pending" => {
                // Model-only transition preparing a tag-side pending commit check.
            }
            "end denied" => {
                let probe_end = [0x00u8, wire::CMD_PIPE_WRITE_END as u8, 0];
                let mut gate_out = [0u8; 3];
                let Some(n) = auth_dev.check_frame_plaintext(&probe_end, now_ms, &mut gate_out)
                else {
                    return Err(ctx_err(
                        step,
                        ev,
                        "expected AuthRequired on deniedEnd".into(),
                    ));
                };
                if &gate_out[..n] != curr.reply.as_slice() {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!(
                            "deniedEnd reply mismatch: expected {:?}, got {:?}",
                            curr.reply,
                            &gate_out[..n]
                        ),
                    ));
                }
            }
            "tag commit" => {
                // After re-auth, auth gate must allow CMD_PIPE_WRITE_END.
                let probe_end = [0x00u8, wire::CMD_PIPE_WRITE_END as u8, 0];
                let mut gate_out = [0u8; 3];
                if let Some(n) = auth_dev.check_frame_plaintext(&probe_end, now_ms, &mut gate_out) {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!(
                            "expected authorized tag commit, got rejection {:02x?}",
                            &gate_out[..n]
                        ),
                    ));
                }
            }
            "pipe end ack" => {
                let tx = pipe_tx.as_mut().expect("pipe_tx active on pipe end ack");
                let src = pipe_src.as_mut().expect("pipe_src active on pipe end ack");
                let rx = pipe_rx.as_mut().expect("pipe_rx active on pipe end ack");

                // If partial (258 B), flush the 1 padding byte so PipeReceiver has all expected bytes.
                if curr.partial {
                    let mut pad_wire = [0u8; 8];
                    let mut pad_ack = [0u8; 8];
                    let p = tx.poll_tx(src, &mut pad_wire).expect("poll partial pad");
                    if let PipeSendStep::TransmitData { tx_id, len, .. } = p.step {
                        assert!(tx.on_tx_completed_with_source(tx_id, src).matched);
                        let r = rx
                            .handle_frame(
                                &pad_wire[..len],
                                &mut pipe_inflater,
                                &mut pipe_reorder,
                                &mut pad_ack,
                                |_, _| -> Result<(), ()> { Ok(()) },
                            )
                            .expect("rx pad");
                        tx.on_frame(&pad_ack[..r.reply_len], src)
                            .expect("tx pad SACK");
                    }
                }

                // Poll explicit CMD_PIPE_WRITE_END (`0x0082`).
                let mut end_wire = [0u8; 16];
                let p = tx.poll_tx(src, &mut end_wire).expect("poll END");
                let PipeSendStep::TransmitEnd { tx_id, len } = p.step else {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!("expected TransmitEnd, got {:?}", p.step),
                    ));
                };
                assert!(tx.on_tx_completed_with_source(tx_id, src).matched);

                // Check auth gate allows END.
                let mut gate_out = [0u8; 3];
                if let Some(n) =
                    auth_dev.check_frame_plaintext(&end_wire[..len], now_ms, &mut gate_out)
                {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!(
                            "unexpected auth rejection on pipe end: {:02x?}",
                            &gate_out[..n]
                        ),
                    ));
                }

                let mut end_reply = [0u8; 8];
                let r = rx
                    .handle_frame(
                        &end_wire[..len],
                        &mut pipe_inflater,
                        &mut pipe_reorder,
                        &mut end_reply,
                        |_, _| -> Result<(), ()> { Ok(()) },
                    )
                    .expect("rx END");
                if &end_reply[..r.reply_len] != curr.reply.as_slice() {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!(
                            "pipe end ack reply mismatch: expected {:?}, got {:?}",
                            curr.reply,
                            &end_reply[..r.reply_len]
                        ),
                    ));
                }
                let (PipeEvent::EndAcked, _) = tx
                    .on_frame(&end_reply[..r.reply_len], src)
                    .map_err(|e| ctx_err(step, ev, format!("tx EndAcked failed: {e:?}")))?
                else {
                    return Err(ctx_err(step, ev, "expected PipeEvent::EndAcked".into()));
                };
                if rx.phase() != PipeReceivePhase::Refreshing {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!(
                            "expected PipeReceivePhase::Refreshing, got {:?}",
                            rx.phase()
                        ),
                    ));
                }
                // Byte-exact reconstruction invariant at Pipe END ACK.
                if pipe_delivered != [Some(MODEL_SOURCE[0]), Some(MODEL_SOURCE[1])] {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!("byte-exact reconstruction failed at END: {pipe_delivered:?}"),
                    ));
                }
            }
            "pipe refresh" => {
                if let (Some(tx), Some(src), Some(rx)) =
                    (pipe_tx.as_mut(), pipe_src.as_mut(), pipe_rx.as_mut())
                {
                    if rx.phase() == PipeReceivePhase::Refreshing {
                        let mut ref_reply = [0u8; 8];
                        let r = rx
                            .complete_refresh(true, &mut ref_reply)
                            .expect("complete_refresh");
                        if &ref_reply[..r.reply_len] != curr.reply.as_slice() {
                            return Err(ctx_err(
                                step,
                                ev,
                                format!(
                                    "pipe refresh reply mismatch: expected {:?}, got {:?}",
                                    curr.reply,
                                    &ref_reply[..r.reply_len]
                                ),
                            ));
                        }
                        let (PipeEvent::Complete { .. }, _) = tx
                            .on_frame(&ref_reply[..r.reply_len], src)
                            .map_err(|e| ctx_err(step, ev, format!("tx refresh failed: {e:?}")))?
                        else {
                            return Err(ctx_err(step, ev, "expected PipeEvent::Complete".into()));
                        };
                    }
                }
            }
            "compressed direct start" => {
                let req = ImageUploadRequest {
                    kind: UpdateKind::Full,
                    width: 8,
                    height: 2,
                    partial_rect: None,
                    baseline: UploadBaseline::None,
                    proposed_etag: None,
                    compression: CompressionPolicy::PreferCompressed,
                    uncompressed_size: 2,
                };
                // max_payload = 3 => 2-byte Direct opcode + 1-byte payload per DATA frame!
                let ctx = ImageUploadContext::new(
                    TransferCapabilities {
                        supports_pipe: false,
                        supports_compression: true,
                        supports_partial: false,
                        is_1bpp: true,
                    },
                    true,
                    16,
                    DirectSecurity::Plaintext,
                    1,
                );
                // Override max_payload = 3? Note: Direct compressed START is 6 bytes, so use max_payload = 6
                // and let DirectDualSource yield 1 byte per pull_direct_chunk (just like streaming generators)!
                let mut upload = ImageUpload::new(req, ctx).expect("init Direct ImageUpload");
                let mut src = DirectDualSource::new();
                let mut out = [0u8; 16];
                let UploadPoll::Transmit { token, len, .. } = upload
                    .poll_transmit(&mut src, &mut out)
                    .expect("poll compressed Direct START")
                else {
                    return Err(ctx_err(
                        step,
                        ev,
                        "expected Transmit for compressed Direct START".into(),
                    ));
                };
                assert_eq!(len, 6);
                assert_eq!(&out[..2], &[0x00, wire::CMD_DIRECT_WRITE_START as u8]);
                assert!(upload.on_write_completed(token, &mut src).matched);
                // Advance cursor to 1 to match Quint model's consumed prefix before refusal.
                src.cursor = 1;

                let rx = DirectReceiver::new(DirectReceiverConfig {
                    panel_width: 8,
                    panel_height: 2,
                    expected_frame_bytes: 2,
                    supports_compression: false,
                    supports_partial: false,
                    is_1bpp: true,
                    initial_etag: Some(current_device_etag),
                })
                .expect("valid DirectReceiverConfig");

                direct_upload = Some(upload);
                direct_src = Some(src);
                direct_rx = Some(rx);
                direct_delivered.clear();
            }
            "compression refused" => {
                let upload = direct_upload.as_mut().expect("direct_upload active");
                let src = direct_src.as_mut().expect("direct_src active");
                upload
                    .on_notification(&curr.refusal, src)
                    .map_err(|e| ctx_err(step, ev, format!("compression refusal failed: {e:?}")))?;
                if src.cursor != 0 || upload.active_encoding() != UploadEncoding::Uncompressed {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!(
                            "expected rewind to cursor=0 & Uncompressed, got cursor={}, enc={:?}",
                            src.cursor,
                            upload.active_encoding()
                        ),
                    ));
                }
            }
            "restart raw" => {
                let upload = direct_upload.as_mut().expect("direct_upload active");
                let src = direct_src.as_mut().expect("direct_src active");
                let rx = direct_rx.as_mut().expect("direct_rx active");
                let mut out = [0u8; 16];
                let UploadPoll::Transmit { token, len, .. } =
                    upload
                        .poll_transmit(src, &mut out)
                        .map_err(|e| ctx_err(step, ev, format!("poll bare START failed: {e:?}")))?
                else {
                    return Err(ctx_err(step, ev, "expected bare START Transmit".into()));
                };
                assert_eq!(&out[..len], &[0x00, wire::CMD_DIRECT_WRITE_START as u8]);
                assert!(upload.on_write_completed(token, src).matched);

                let mut reply = [0u8; 8];
                let mut no_inf = NoInflater;
                let r = rx
                    .handle_frame(
                        &out[..len],
                        &mut no_inf,
                        &mut reply,
                        |_, _| -> Result<(), ()> { Ok(()) },
                    )
                    .expect("rx bare START");
                upload
                    .on_notification(&reply[..r.reply_len], src)
                    .map_err(|e| ctx_err(step, ev, format!("bare START ACK failed: {e:?}")))?;
            }
            "raw data" => {
                let upload = direct_upload.as_mut().expect("direct_upload active");
                let src = direct_src.as_mut().expect("direct_src active");
                let rx = direct_rx.as_mut().expect("direct_rx active");
                let mut out = [0u8; 16];
                let UploadPoll::Transmit { token, len, .. } =
                    upload
                        .poll_transmit(src, &mut out)
                        .map_err(|e| ctx_err(step, ev, format!("poll raw DATA failed: {e:?}")))?
                else {
                    return Err(ctx_err(step, ev, "expected raw DATA Transmit".into()));
                };
                assert!(upload.on_write_completed(token, src).matched);

                let mut reply = [0u8; 8];
                let mut no_inf = NoInflater;
                let r = rx
                    .handle_frame(
                        &out[..len],
                        &mut no_inf,
                        &mut reply,
                        |_, chunk| -> Result<(), ()> {
                            direct_delivered.extend_from_slice(chunk);
                            Ok(())
                        },
                    )
                    .expect("rx raw DATA");
                upload
                    .on_notification(&reply[..r.reply_len], src)
                    .map_err(|e| ctx_err(step, ev, format!("raw DATA ACK failed: {e:?}")))?;

                if direct_delivered != curr.raw {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!(
                            "raw DATA mismatch: expected {:?}, got {:?}",
                            curr.raw, direct_delivered
                        ),
                    ));
                }
            }
            "direct complete" => {
                let upload = direct_upload.as_mut().expect("direct_upload active");
                let src = direct_src.as_mut().expect("direct_src active");
                let rx = direct_rx.as_mut().expect("direct_rx active");
                let mut out = [0u8; 16];
                let UploadPoll::Transmit { token, len, .. } =
                    upload
                        .poll_transmit(src, &mut out)
                        .map_err(|e| ctx_err(step, ev, format!("poll Direct END failed: {e:?}")))?
                else {
                    return Err(ctx_err(step, ev, "expected Direct END Transmit".into()));
                };
                assert!(upload.on_write_completed(token, src).matched);

                let mut reply = [0u8; 8];
                let mut no_inf = NoInflater;
                let r = rx
                    .handle_frame(
                        &out[..len],
                        &mut no_inf,
                        &mut reply,
                        |_, _| -> Result<(), ()> { Ok(()) },
                    )
                    .expect("rx Direct END");
                assert!(matches!(
                    r.event,
                    DirectReceiveEvent::RefreshRequested { .. }
                ));
                upload
                    .on_notification(&reply[..r.reply_len], src)
                    .map_err(|e| ctx_err(step, ev, format!("Direct END ACK failed: {e:?}")))?;

                let ref_out = rx
                    .complete_refresh(true, &mut reply)
                    .expect("Direct refresh");
                if &reply[..ref_out.reply_len] != curr.reply.as_slice() {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!(
                            "direct complete reply mismatch: expected {:?}, got {:?}",
                            curr.reply,
                            &reply[..ref_out.reply_len]
                        ),
                    ));
                }
                let ev_out = upload
                    .on_notification(&reply[..ref_out.reply_len], src)
                    .map_err(|e| {
                        ctx_err(step, ev, format!("Direct refresh notify failed: {e:?}"))
                    })?;
                let Some(comp) = ev_out.completed else {
                    return Err(ctx_err(
                        step,
                        ev,
                        "expected Direct upload completion".into(),
                    ));
                };
                assert!(comp.compression_downgraded);
                if direct_delivered != MODEL_SOURCE {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!("Direct raw replay mismatch: expected {MODEL_SOURCE:?}, got {direct_delivered:?}"),
                    ));
                }
            }
            other => {
                return Err(ctx_err(
                    step,
                    other,
                    format!("unhandled Quint event: {other}"),
                ));
            }
        }
    }

    Ok(())
}

#[test]
fn od23_replay_all_12_quint_observation_witnesses() {
    let Some((witnesses_dir, _)) = ensure_quint_fixtures() else {
        return;
    };
    for witness in OBSERVATIONS {
        let path = witnesses_dir.join(format!("{witness}.itf.json"));
        let states = parse_itf_trace(&path);
        replay_trace(witness, &states)
            .unwrap_or_else(|err| panic!("Quint observation witness failed: {err}"));
    }
}

#[test]
fn od23_replay_500_seeded_quint_itf_traces() {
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
            .unwrap_or_else(|err| panic!("Quint 500-trace replay failed: {err}"));
        replayed += 1;
    }
    assert_eq!(replayed, EXPECTED_TRACE_COUNT);
    assert!(total_steps >= EXPECTED_TRACE_COUNT * 2);
}

#[test]
fn od23_replay_sensitivity_detects_corrupted_witness() {
    let Some((witnesses_dir, _)) = ensure_quint_fixtures() else {
        return;
    };
    let path = witnesses_dir.join("Legacy70.itf.json");
    let mut states = parse_itf_trace(&path);
    // Corrupt the expected raw byte in the final raw data step -> replay MUST fail with diagnostics.
    let corrupted = states
        .iter_mut()
        .find(|s| s.event == "raw data" && !s.raw.is_empty())
        .expect("Legacy70 witness must contain a raw data step");
    corrupted.raw[0] ^= 0xFF;

    let err = replay_trace("Legacy70-mutated", &states)
        .expect_err("corrupted witness must be rejected by replay");
    assert!(err.contains("seed=42"));
    assert!(err.contains("trace=Legacy70-mutated"));
    assert!(err.contains("raw data"));
}
