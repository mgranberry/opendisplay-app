//! Replay Quint ITF traces (`specs/sec2_claim.qnt`) directly against the real
//! `od-device::security` SEC2 claiming & physical claim-window state machines:
//! - `od_device::security::{ClaimWindow, BoardClaimWindow}`
//! - `od_device::security::{LiveSec2Session, DeviceSecurityConfig, Sec2CommitError, encode_sec_status_reply}`
//! - `od_crypto_rust::handshake::{Sec2ClaimClient, Sec2Reassembler, encode_sec2_fragments}`
//! - `od_crypto_rust::sec2::ecdh::EphemeralKeyPair` + `SoftwareAes128` + `SoftwareP256`
//!
//! Generates (and caches by spec SHA-256 digest under `target/sec2-claim-itf/` or
//! `OD_SEC2_CLAIM_ITF_CACHE_DIR`) using a local `quint` binary on `PATH` or pinned
//! `@informalsystems/quint@0.35.0` via `npx`:
//! 1. All 7 named observation witnesses (`BleClaimSuccess`, `CompetingBusyReject`,
//!    `CommitFailureRecovery`, `WindowExpiryReject`, `UnauthorizedLockedReject`,
//!    `DisconnectReleasesReservation`, `StaleTokenFenced`).
//! 2. 250 seeded simulation traces (`seed = 42`, `--max-steps=40`, `--n-traces=250`).
//!
//! Offline / CI behavior:
//! - If valid pre-cached traces exist under `OD_SEC2_CLAIM_ITF_CACHE_DIR` (or
//!   `target/sec2-claim-itf/`), they are replayed directly with zero external process calls.
//! - Otherwise, a local `quint` binary is preferred over `npx`.
//! - If neither pre-cached traces nor a runnable Quint binary is available, the tests
//!   skip cleanly with a diagnostic note unless `OD_REQUIRE_QUINT=1` is set.

use std::cell::{Cell, RefCell};
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Command;
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::task::{Context, Poll, Waker};

use od_crypto_rust::handshake::{
    encode_sec2_fragments, Sec2ClaimClient, Sec2Reassembler, SEC2_MAX_BODY_LEN,
};
use od_crypto_rust::sec2::ecdh::{EphemeralKeyPair, SoftwareP256};
use od_crypto_rust::{RandomSource, SoftwareAes128};
use od_device::control::{
    BlockCipher128, BoardCrypto, ControlCommitError, DeviceControl, DeviceIdentConfig, P256Provider,
};
use od_device::security::{
    encode_sec_status_reply, BoardClaimWindow, ClaimWindow, DeviceSecurityConfig, LiveSec2Outcome,
    LiveSec2Session, Sec2CommitError, Sec2LogicalReply,
};
use od_device::DisplayConfiguration;
use od_proto::generated::wire_constants as wire;
use od_proto::identity::FirmwareTarget;
use serde_json::Value;
use sha2::{Digest, Sha256};

const QUINT_PKG: &str = "@informalsystems/quint@0.35.0";
const SEED: u64 = 42;
const EXPECTED_TRACE_COUNT: usize = 250;
const BASE_TIME_SECS: u32 = 100;
const WINDOW_DURATION_SECS: u16 = 2;
const FRAG_MAX: usize = 64;
const DEVICE_UID: [u8; 8] = [0xA1, 0xB2, 0xC3, 0xD4, 0xE5, 0xF6, 0x07, 0x18];

const T_BLE: u8 = 1;
const T_IP: u8 = 2;

const OBSERVATIONS: [&str; 7] = [
    "BleClaimSuccess",
    "CompetingBusyReject",
    "CommitFailureRecovery",
    "WindowExpiryReject",
    "UnauthorizedLockedReject",
    "DisconnectReleasesReservation",
    "StaleTokenFenced",
];

// ---- Shared board-level ClaimWindow singleton (matches real board wiring) ----

static REPLAY_SERIALIZER: Mutex<()> = Mutex::new(());
static SHARED_CLAIM_WINDOW: Mutex<ClaimWindow> = Mutex::new(ClaimWindow::new());
static SHARED_NOW_SECS: AtomicU32 = AtomicU32::new(BASE_TIME_SECS);

fn with_shared_claim_window(f: &mut dyn FnMut(&ClaimWindow)) {
    let guard = SHARED_CLAIM_WINDOW
        .lock()
        .expect("lock shared claim window");
    f(&guard);
}

fn shared_now_secs() -> u32 {
    SHARED_NOW_SECS.load(Ordering::Relaxed)
}

static BOARD_CLAIM_WINDOW: BoardClaimWindow =
    BoardClaimWindow::new(with_shared_claim_window, shared_now_secs);

fn reset_board_claim_window() {
    let mut guard = SHARED_CLAIM_WINDOW
        .lock()
        .expect("lock shared claim window");
    *guard = ClaimWindow::new();
    SHARED_NOW_SECS.store(BASE_TIME_SECS, Ordering::Relaxed);
}

// ---- ITF JSON parsing ----

#[derive(Clone, Debug, PartialEq, Eq)]
struct ModelTransportState {
    phase: String,
    pending_gen: u32,
    held_token: u32,
    session_active: bool,
    session_key: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ModelState {
    index: usize,
    win_gen: u32,
    win_deadline: u32,
    reserved_token: u32,
    next_token: u32,
    clock: u32,
    claimed: bool,
    owner_transport: u8,
    key_epoch: u32,
    ble: ModelTransportState,
    ip: ModelTransportState,
    stale_token: u32,
    last_transport: u8,
    last_err: String,
    had_busy_reject: bool,
    had_unauthorized_reject: bool,
    had_expiry_reject: bool,
    had_commit_failure_release: bool,
    had_disconnect_abort: bool,
    had_stale_fence: bool,
    had_key_rotation: bool,
    unauthorized_commit_violation: bool,
    dual_reservation_violation: bool,
    stale_fence_violation: bool,
    session_leak_violation: bool,
    event: String,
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

fn parse_u32(v: &Value) -> u32 {
    u32::try_from(parse_bigint(v)).expect("u32 value")
}

fn parse_u8(v: &Value) -> u8 {
    u8::try_from(parse_bigint(v)).expect("u8 value")
}

fn parse_transport(v: &Value) -> ModelTransportState {
    ModelTransportState {
        phase: v["phase"].as_str().expect("phase").to_owned(),
        pending_gen: parse_u32(&v["pendingGen"]),
        held_token: parse_u32(&v["heldToken"]),
        session_active: v["sessionActive"].as_bool().expect("sessionActive"),
        session_key: parse_u32(&v["sessionKey"]),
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
                win_gen: parse_u32(&s["winGen"]),
                win_deadline: parse_u32(&s["winDeadline"]),
                reserved_token: parse_u32(&s["reservedToken"]),
                next_token: parse_u32(&s["nextToken"]),
                clock: parse_u32(&s["clock"]),
                claimed: s["claimed"].as_bool().expect("claimed"),
                owner_transport: parse_u8(&s["ownerTransport"]),
                key_epoch: parse_u32(&s["keyEpoch"]),
                ble: parse_transport(&s["ble"]),
                ip: parse_transport(&s["ip"]),
                stale_token: parse_u32(&s["staleToken"]),
                last_transport: parse_u8(&s["lastTransport"]),
                last_err: s["lastErr"].as_str().expect("lastErr").to_owned(),
                had_busy_reject: s["hadBusyReject"].as_bool().expect("hadBusyReject"),
                had_unauthorized_reject: s["hadUnauthorizedReject"]
                    .as_bool()
                    .expect("hadUnauthorizedReject"),
                had_expiry_reject: s["hadExpiryReject"].as_bool().expect("hadExpiryReject"),
                had_commit_failure_release: s["hadCommitFailureRelease"]
                    .as_bool()
                    .expect("hadCommitFailureRelease"),
                had_disconnect_abort: s["hadDisconnectAbort"]
                    .as_bool()
                    .expect("hadDisconnectAbort"),
                had_stale_fence: s["hadStaleFence"].as_bool().expect("hadStaleFence"),
                had_key_rotation: s["hadKeyRotation"].as_bool().expect("hadKeyRotation"),
                unauthorized_commit_violation: s["unauthorizedCommitViolation"]
                    .as_bool()
                    .expect("unauthorizedCommitViolation"),
                dual_reservation_violation: s["dualReservationViolation"]
                    .as_bool()
                    .expect("dualReservationViolation"),
                stale_fence_violation: s["staleFenceViolation"]
                    .as_bool()
                    .expect("staleFenceViolation"),
                session_leak_violation: s["sessionLeakViolation"]
                    .as_bool()
                    .expect("sessionLeakViolation"),
                event: s["event"].as_str().expect("event").to_owned(),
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
    let bytes = fs::read(root.join("specs/sec2_claim.qnt")).expect("read specs/sec2_claim.qnt");
    hasher.update(bytes);
    hasher.update(SEED.to_le_bytes());
    hasher.update((EXPECTED_TRACE_COUNT as u64).to_le_bytes());
    for obs in OBSERVATIONS {
        hasher.update(obs.as_bytes());
    }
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
        std::env::var("OD_REQUIRE_QUINT").as_deref(),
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
        let base_dir = std::env::var_os("OD_SEC2_CLAIM_ITF_CACHE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| root.join("target/sec2-claim-itf"));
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
                        "OD_REQUIRE_QUINT is set, cache {} is missing/stale, and Quint is unavailable: {reason}",
                        base_dir.display()
                    );
                }
                return FixtureState::Unavailable(reason);
            }
        };

        let _ = fs::remove_dir_all(&base_dir);
        fs::create_dir_all(&witnesses_dir).expect("create witnesses dir");
        fs::create_dir_all(&traces_dir).expect("create traces dir");

        let spec = root.join("specs/sec2_claim.qnt");

        for witness in OBSERVATIONS {
            let out_file = witnesses_dir.join(format!("{witness}.itf.json"));
            let output = runner
                .command(&root)
                .args([
                    "run",
                    spec.to_str().expect("utf8 spec path"),
                    "--backend=typescript",
                    &format!("--seed={SEED}"),
                    "--max-steps=40",
                    "--max-samples=10000",
                    &format!("--observation={witness}"),
                    &format!("--out-itf={}", out_file.to_str().expect("utf8 out path")),
                ])
                .output()
                .expect("invoke quint for observation witness");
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

        let pattern = traces_dir.join("trace_{seq}.itf.json");
        let output = runner
            .command(&root)
            .args([
                "run",
                spec.to_str().expect("utf8 spec path"),
                "--backend=typescript",
                &format!("--seed={SEED}"),
                "--max-steps=40",
                &format!("--max-samples={EXPECTED_TRACE_COUNT}"),
                &format!("--n-traces={EXPECTED_TRACE_COUNT}"),
                &format!("--out-itf={}", pattern.to_str().expect("utf8 pattern")),
            ])
            .output()
            .expect("invoke quint for simulation traces");
        assert!(
            output.status.success(),
            "quint simulation trace generation failed: {}",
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
                "note: skipping SEC2 claim Quint ITF replay ({reason}); install `quint`, pre-populate target/sec2-claim-itf, or set OD_SEC2_CLAIM_ITF_CACHE_DIR (set OD_REQUIRE_QUINT=1 to fail hard)"
            );
            None
        }
    }
}

// ---- Production DeviceControl & BoardCrypto adapter ----

struct DetRng(u8);

impl RandomSource for DetRng {
    type Error = core::convert::Infallible;

    fn fill_random(&mut self, dest: &mut [u8]) -> Result<(), Self::Error> {
        for b in dest {
            self.0 = self.0.wrapping_mul(31).wrapping_add(17);
            *b = self.0;
        }
        Ok(())
    }
}

#[derive(Default)]
struct SharedDeviceStore {
    config_blob: Vec<u8>,
    commit_count: usize,
}

struct ManualCommitFuture {
    gate: Rc<Cell<Option<Result<(), ControlCommitError>>>>,
}

impl Future for ManualCommitFuture {
    type Output = Result<(), ControlCommitError>;

    fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        match self.gate.take() {
            Some(res) => Poll::Ready(res),
            None => Poll::Pending,
        }
    }
}

struct ReplayControl {
    store: Rc<RefCell<SharedDeviceStore>>,
    cached_config: Vec<u8>,
    commit_gate: Rc<Cell<Option<Result<(), ControlCommitError>>>>,
    rng_seed: u8,
}

impl ReplayControl {
    fn new(
        store: Rc<RefCell<SharedDeviceStore>>,
        commit_gate: Rc<Cell<Option<Result<(), ControlCommitError>>>>,
        rng_seed: u8,
    ) -> Self {
        let cached_config = store.borrow().config_blob.clone();
        Self {
            store,
            cached_config,
            commit_gate,
            rng_seed,
        }
    }

    fn sync_config(&mut self) {
        self.cached_config = self.store.borrow().config_blob.clone();
    }
}

impl BoardCrypto for ReplayControl {
    fn fill_auth_random(&mut self, dest: &mut [u8]) -> bool {
        for b in dest {
            self.rng_seed = self.rng_seed.wrapping_mul(29).wrapping_add(13);
            *b = self.rng_seed.max(1);
        }
        true
    }

    fn aes_engine(&self) -> &dyn BlockCipher128 {
        &SoftwareAes128
    }

    fn p256_engine(&self) -> &dyn P256Provider {
        &SoftwareP256
    }

    fn sec2_uid(&self) -> [u8; 8] {
        DEVICE_UID
    }

    fn claim_window(&self) -> Option<&BoardClaimWindow> {
        Some(&BOARD_CLAIM_WINDOW)
    }
}

impl DeviceControl for ReplayControl {
    type Crypto = Self;

    fn board_crypto(&self) -> &Self::Crypto {
        self
    }

    fn board_crypto_mut(&mut self) -> &mut Self::Crypto {
        self
    }

    fn ident(&self) -> DeviceIdentConfig {
        DeviceIdentConfig {
            display: DisplayConfiguration {
                width: 800,
                height: 480,
                color_scheme: 0,
                supports_partial: true,
            },
            target: FirmwareTarget::Nrf52840,
            panel_ic_type: 1,
            board: None,
        }
    }

    fn current_config(&self) -> &[u8] {
        &self.cached_config
    }

    async fn commit_config(&mut self, blob: &[u8]) -> Result<(), ControlCommitError> {
        let staged = blob.to_vec();
        ManualCommitFuture {
            gate: Rc::clone(&self.commit_gate),
        }
        .await?;
        self.cached_config = staged.clone();
        let mut store = self.store.borrow_mut();
        store.config_blob = staged;
        store.commit_count += 1;
        Ok(())
    }

    fn reboot(&mut self) -> ! {
        unreachable!("SEC2 claim replay does not reboot")
    }
}

// ---- Per-transport replay slot ----

struct ActiveClaimClient {
    client: Sec2ClaimClient,
    nonce_body: Option<Vec<u8>>,
    confirm_body: Option<Vec<u8>>,
}

type PendingCommitOutput = (
    LiveSec2Session,
    ReplayControl,
    Vec<u8>,
    LiveSec2Outcome,
    Option<Sec2LogicalReply>,
);
type PendingCommitFuture = Pin<Box<dyn Future<Output = PendingCommitOutput>>>;

struct TransportSlot {
    sec2: Option<LiveSec2Session>,
    ctrl: Option<ReplayControl>,
    scratch: Option<Vec<u8>>,
    commit_gate: Rc<Cell<Option<Result<(), ControlCommitError>>>>,
    client: Option<ActiveClaimClient>,
    pending_commit: Option<PendingCommitFuture>,
    host_rng: DetRng,
}

impl TransportSlot {
    fn new(store: Rc<RefCell<SharedDeviceStore>>, rng_seed: u8) -> Self {
        let commit_gate = Rc::new(Cell::new(None));
        let ctrl = ReplayControl::new(store, Rc::clone(&commit_gate), rng_seed);
        let sec2 = LiveSec2Session::new_unclaimed(DEVICE_UID, 0, 60, FRAG_MAX);
        Self {
            sec2: Some(sec2),
            ctrl: Some(ctrl),
            scratch: Some(vec![0u8; 512]),
            commit_gate,
            client: None,
            pending_commit: None,
            host_rng: DetRng(rng_seed.wrapping_add(7)),
        }
    }

    fn is_active_session(&self) -> Option<bool> {
        self.sec2.as_ref().map(LiveSec2Session::is_active)
    }

    fn run_sync_step(
        &mut self,
        sub_op: u8,
        body: &[u8],
    ) -> (LiveSec2Outcome, Option<Sec2LogicalReply>) {
        let mut frags = Vec::new();
        encode_sec2_fragments(wire::CMD_SEC_CLAIM as u8, sub_op, body, FRAG_MAX, |f| {
            frags.push(f.to_vec());
            Ok::<(), ()>(())
        })
        .expect("encode claim fragments");

        let sec2 = self.sec2.as_mut().expect("sec2 available");
        let ctrl = self.ctrl.as_mut().expect("ctrl available");
        let scratch = self.scratch.as_mut().expect("scratch available");
        ctrl.sync_config();
        sec2.set_claim_mode(ctrl.board_crypto().sec2_claim_mode());

        let mut last_outcome = LiveSec2Outcome::NeedMoreFragments;
        let mut last_reply = None;
        for frag in &frags {
            let (outcome, reply) = poll_ready_once(sec2.step_fragment(frag, false, ctrl, scratch));
            last_outcome = outcome;
            if reply.is_some() {
                last_reply = reply;
            }
        }
        (last_outcome, last_reply)
    }

    fn start_suspended_confirm(&mut self, body: Vec<u8>) -> Result<(), String> {
        let mut frags = Vec::new();
        encode_sec2_fragments(
            wire::CMD_SEC_CLAIM as u8,
            wire::OD_SEC2_CLAIM_CONFIRM as u8,
            &body,
            FRAG_MAX,
            |f| {
                frags.push(f.to_vec());
                Ok::<(), ()>(())
            },
        )
        .expect("encode confirm fragments");

        let mut sec2 = self.sec2.take().expect("sec2 available for commit");
        let mut ctrl = self.ctrl.take().expect("ctrl available for commit");
        let mut scratch = self.scratch.take().expect("scratch available for commit");
        ctrl.sync_config();
        sec2.set_claim_mode(ctrl.board_crypto().sec2_claim_mode());
        self.commit_gate.set(None);

        let mut fut: PendingCommitFuture = Box::pin(async move {
            let mut last_outcome = LiveSec2Outcome::NeedMoreFragments;
            let mut last_reply = None;
            for frag in &frags {
                let (outcome, reply) = sec2
                    .step_fragment(frag, false, &mut ctrl, &mut scratch)
                    .await;
                last_outcome = outcome;
                if reply.is_some() {
                    last_reply = reply;
                }
            }
            (sec2, ctrl, scratch, last_outcome, last_reply)
        });

        let mut cx = Context::from_waker(Waker::noop());
        match fut.as_mut().poll(&mut cx) {
            Poll::Pending => {
                self.pending_commit = Some(fut);
                Ok(())
            }
            Poll::Ready((sec2, ctrl, scratch, outcome, _reply)) => {
                self.sec2 = Some(sec2);
                self.ctrl = Some(ctrl);
                self.scratch = Some(scratch);
                Err(format!(
                    "expected suspended commit_config (Poll::Pending), got Poll::Ready({outcome:?})"
                ))
            }
        }
    }

    fn finish_suspended_confirm(
        &mut self,
        result: Result<(), ControlCommitError>,
    ) -> Result<(LiveSec2Outcome, Option<Sec2LogicalReply>), String> {
        let mut fut = self
            .pending_commit
            .take()
            .ok_or_else(|| "missing pending_commit future".to_owned())?;
        self.commit_gate.set(Some(result));
        let mut cx = Context::from_waker(Waker::noop());
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready((sec2, ctrl, scratch, outcome, reply)) => {
                self.sec2 = Some(sec2);
                self.ctrl = Some(ctrl);
                self.scratch = Some(scratch);
                Ok((outcome, reply))
            }
            Poll::Pending => Err("pending_commit did not complete after setting gate".to_owned()),
        }
    }
}

fn poll_ready_once<F: Future>(fut: F) -> F::Output {
    let mut fut = std::pin::pin!(fut);
    let mut cx = Context::from_waker(Waker::noop());
    match fut.as_mut().poll(&mut cx) {
        Poll::Ready(out) => out,
        Poll::Pending => panic!("sync step_fragment unexpectedly pending"),
    }
}

fn reassemble_logical_reply(reply: &Sec2LogicalReply) -> Vec<u8> {
    let mut frags = Vec::new();
    reply
        .stream_fragments(FRAG_MAX, |f| {
            frags.push(f.to_vec());
            Ok::<(), ()>(())
        })
        .expect("stream reply fragments");
    let mut rx = Sec2Reassembler::new();
    let mut out = None;
    for f in &frags {
        if let Some(msg) = rx.push(f).expect("reassemble reply") {
            out = Some(msg.body.to_vec());
        }
    }
    out.expect("complete reassembled reply")
}

// ---- Trace replay engine ----

fn replay_trace(trace_name: &str, states: &[ModelState]) -> Result<(), String> {
    assert!(!states.is_empty(), "{trace_name}: empty trace");
    let ctx_err = |step: usize, event: &str, msg: String| -> String {
        format!("seed={SEED} trace={trace_name} step={step} event={event:?}: {msg}")
    };

    reset_board_claim_window();

    let store = Rc::new(RefCell::new(SharedDeviceStore::default()));
    let mut ble = TransportSlot::new(Rc::clone(&store), 0x21);
    let mut ip = TransportSlot::new(Rc::clone(&store), 0x73);

    for i in 1..states.len() {
        let prev = &states[i - 1];
        let curr = &states[i];

        if curr.unauthorized_commit_violation
            || curr.dual_reservation_violation
            || curr.stale_fence_violation
            || curr.session_leak_violation
        {
            return Err(ctx_err(
                curr.index,
                &curr.event,
                "model safety violation latch became true".into(),
            ));
        }

        // Stuttering step (`s' = s`).
        if curr.event == prev.event
            && curr.win_gen == prev.win_gen
            && curr.win_deadline == prev.win_deadline
            && curr.reserved_token == prev.reserved_token
            && curr.clock == prev.clock
            && curr.claimed == prev.claimed
            && curr.key_epoch == prev.key_epoch
            && curr.ble == prev.ble
            && curr.ip == prev.ip
            && curr.stale_token == prev.stale_token
        {
            continue;
        }

        let step = curr.index;
        let ev = curr.event.as_str();

        let target = if curr.last_transport == T_BLE {
            Some(&mut ble)
        } else if curr.last_transport == T_IP {
            Some(&mut ip)
        } else {
            None
        };

        match ev {
            "open_window" => {
                let win_gen = BOARD_CLAIM_WINDOW.open_for(WINDOW_DURATION_SECS);
                if win_gen != curr.win_gen {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!("open_for returned gen {win_gen}, expected {}", curr.win_gen),
                    ));
                }
                if BOARD_CLAIM_WINDOW.remaining_s() != WINDOW_DURATION_SECS {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!(
                            "remaining_s={} after open_for",
                            BOARD_CLAIM_WINDOW.remaining_s()
                        ),
                    ));
                }
            }
            "close_window" => {
                let win_gen = BOARD_CLAIM_WINDOW.open_for(0);
                if win_gen != 0 || BOARD_CLAIM_WINDOW.active_generation().is_some() {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!("close_window left gen={win_gen} active"),
                    ));
                }
            }
            "tick" => {
                SHARED_NOW_SECS.store(BASE_TIME_SECS + curr.clock, Ordering::Relaxed);
            }
            "claim_begin" | "claim_begin_reject" => {
                let slot = target.expect("transport for claim_begin");
                let kp = EphemeralKeyPair::generate(&mut slot.host_rng)
                    .expect("generate host P-256 keypair");
                let mut host_nonce = [0u8; 16];
                slot.host_rng
                    .fill_random(&mut host_nonce)
                    .expect("host nonce");
                let mut client = Sec2ClaimClient::new(DEVICE_UID, kp.public_xy(), host_nonce);
                let mut begin_body = [0u8; SEC2_MAX_BODY_LEN];
                let bl = client
                    .encode_begin_body(60, &mut begin_body)
                    .expect("encode begin body");
                let (outcome, reply) =
                    slot.run_sync_step(wire::OD_SEC2_CLAIM_BEGIN as u8, &begin_body[..bl]);

                if ev == "claim_begin" {
                    if !matches!(outcome, LiveSec2Outcome::Replied) {
                        return Err(ctx_err(
                            step,
                            ev,
                            format!("expected Replied on CLAIM_BEGIN, got {outcome:?}"),
                        ));
                    }
                    let reply_body = reassemble_logical_reply(
                        reply
                            .as_ref()
                            .ok_or_else(|| ctx_err(step, ev, "missing BEGIN reply".into()))?,
                    );
                    let mut nonce_body = [0u8; 16];
                    let nl = client
                        .handle_begin_reply(
                            &reply_body,
                            |qd| kp.agree(qd).map_err(|_| ()),
                            &mut nonce_body,
                        )
                        .map_err(|e| ctx_err(step, ev, format!("handle_begin_reply: {e:?}")))?;
                    slot.client = Some(ActiveClaimClient {
                        client,
                        nonce_body: Some(nonce_body[..nl].to_vec()),
                        confirm_body: None,
                    });
                } else {
                    if !matches!(
                        outcome,
                        LiveSec2Outcome::Error(c) if c == wire::OD_SEC_ERR_NOT_IN_CLAIM_MODE as u8
                    ) || reply.is_some()
                    {
                        return Err(ctx_err(
                            step,
                            ev,
                            format!(
                                "expected NOT_IN_CLAIM_MODE on rejected BEGIN, got {outcome:?}"
                            ),
                        ));
                    }
                    // Verify CMD_SEC_STATUS matches claimed & claim-mode flags.
                    let ctrl = slot.ctrl.as_mut().expect("ctrl");
                    ctrl.sync_config();
                    let mut status = [0u8; wire::OD_SEC2_STATUS_LEN as usize];
                    encode_sec_status_reply(
                        ctrl,
                        slot.sec2.as_ref().expect("sec2").is_active(),
                        &mut status,
                    );
                    let expected_state = if curr.claimed {
                        wire::OD_SEC2_STATE_CLAIMED as u8
                    } else {
                        wire::OD_SEC2_STATE_UNCLAIMED as u8
                    };
                    if status[3] != expected_state {
                        return Err(ctx_err(
                            step,
                            ev,
                            format!(
                                "CMD_SEC_STATUS state={}, expected {expected_state}",
                                status[3]
                            ),
                        ));
                    }
                    if (status[4] & (wire::OD_SEC2_SFLAG_CLAIM_MODE as u8)) != 0 {
                        return Err(ctx_err(
                            step,
                            ev,
                            "CMD_SEC_STATUS unexpectedly advertised CLAIM_MODE while closed/expired"
                                .into(),
                        ));
                    }
                    slot.client = None;
                }
            }
            "claim_nonce" | "claim_nonce_reject" => {
                let slot = target.expect("transport for claim_nonce");
                let nonce_body = slot
                    .client
                    .as_ref()
                    .and_then(|c| c.nonce_body.clone())
                    .ok_or_else(|| ctx_err(step, ev, "missing nonce_body".into()))?;
                let (outcome, reply) =
                    slot.run_sync_step(wire::OD_SEC2_CLAIM_NONCE as u8, &nonce_body);
                if ev == "claim_nonce" {
                    if !matches!(outcome, LiveSec2Outcome::Replied) {
                        return Err(ctx_err(
                            step,
                            ev,
                            format!("expected Replied on CLAIM_NONCE, got {outcome:?}"),
                        ));
                    }
                    let reply_body = reassemble_logical_reply(
                        reply
                            .as_ref()
                            .ok_or_else(|| ctx_err(step, ev, "missing NONCE reply".into()))?,
                    );
                    let active_cli = slot.client.as_mut().expect("active client");
                    let mut confirm_body = [0u8; 16];
                    let (cl, _code) = active_cli
                        .client
                        .handle_nonce_reply::<()>(&reply_body, &mut confirm_body)
                        .map_err(|e| ctx_err(step, ev, format!("handle_nonce_reply: {e:?}")))?;
                    active_cli.confirm_body = Some(confirm_body[..cl].to_vec());
                } else {
                    if !matches!(
                        outcome,
                        LiveSec2Outcome::Error(c) if c == wire::OD_SEC_ERR_NOT_IN_CLAIM_MODE as u8
                    ) || reply.is_some()
                    {
                        return Err(ctx_err(
                            step,
                            ev,
                            format!(
                                "expected NOT_IN_CLAIM_MODE on rejected NONCE, got {outcome:?}"
                            ),
                        ));
                    }
                    slot.client = None;
                }
            }
            "claim_confirm_reject" => {
                let slot = target.expect("transport for claim_confirm_reject");
                let confirm_body = slot
                    .client
                    .as_ref()
                    .and_then(|c| c.confirm_body.clone())
                    .ok_or_else(|| ctx_err(step, ev, "missing confirm_body".into()))?;
                let (outcome, reply) =
                    slot.run_sync_step(wire::OD_SEC2_CLAIM_CONFIRM as u8, &confirm_body);
                if !matches!(
                    outcome,
                    LiveSec2Outcome::Error(c) if c == wire::OD_SEC_ERR_NOT_IN_CLAIM_MODE as u8
                ) || reply.is_some()
                {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!("expected NOT_IN_CLAIM_MODE on rejected CONFIRM, got {outcome:?}"),
                    ));
                }
                slot.client = None;
            }
            "claim_confirm_busy" => {
                let slot = target.expect("transport for claim_confirm_busy");
                let confirm_body = slot
                    .client
                    .as_ref()
                    .and_then(|c| c.confirm_body.clone())
                    .ok_or_else(|| ctx_err(step, ev, "missing confirm_body".into()))?;
                let (outcome, reply) =
                    slot.run_sync_step(wire::OD_SEC2_CLAIM_CONFIRM as u8, &confirm_body);
                if !matches!(
                    outcome,
                    LiveSec2Outcome::Error(c) if c == wire::OD_SEC_ERR_BUSY as u8
                ) || reply.is_some()
                {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!("expected OD_SEC_ERR_BUSY on competing CONFIRM, got {outcome:?}"),
                    ));
                }
                slot.client = None;
            }
            "claim_confirm_reserve" => {
                let slot = target.expect("transport for claim_confirm_reserve");
                let confirm_body = slot
                    .client
                    .as_ref()
                    .and_then(|c| c.confirm_body.clone())
                    .ok_or_else(|| ctx_err(step, ev, "missing confirm_body".into()))?;
                slot.start_suspended_confirm(confirm_body)
                    .map_err(|m| ctx_err(step, ev, m))?;
                // Verify ClaimWindow is actually reserved right now.
                if BOARD_CLAIM_WINDOW.try_reserve(curr.win_gen).is_some() {
                    return Err(ctx_err(
                        step,
                        ev,
                        "ClaimWindow allowed a second concurrent reservation!".into(),
                    ));
                }
            }
            "commit_ok" => {
                let slot = target.expect("transport for commit_ok");
                let prev_key = DeviceSecurityConfig::from_blob(&store.borrow().config_blob)
                    .is_locked()
                    .then(|| {
                        DeviceSecurityConfig::from_blob(&store.borrow().config_blob).encryption_key
                    });
                let (outcome, reply) = slot
                    .finish_suspended_confirm(Ok(()))
                    .map_err(|m| ctx_err(step, ev, m))?;
                let (dev_h2d, dev_d2h) = match outcome {
                    LiveSec2Outcome::Claimed { k_h2d, k_d2h, .. } => (k_h2d, k_d2h),
                    other => {
                        return Err(ctx_err(
                            step,
                            ev,
                            format!("expected LiveSec2Outcome::Claimed, got {other:?}"),
                        ));
                    }
                };
                let reply_body = reassemble_logical_reply(
                    reply
                        .as_ref()
                        .ok_or_else(|| ctx_err(step, ev, "missing CONFIRM reply".into()))?,
                );
                let mut active_cli = slot
                    .client
                    .take()
                    .ok_or_else(|| ctx_err(step, ev, "missing active client".into()))?;
                let cli_out = active_cli
                    .client
                    .handle_confirm_reply::<()>(&reply_body)
                    .map_err(|e| ctx_err(step, ev, format!("handle_confirm_reply: {e:?}")))?;
                if cli_out.session_keys.k_h2d != dev_h2d || cli_out.session_keys.k_d2h != dev_d2h {
                    return Err(ctx_err(
                        step,
                        ev,
                        "client and device derived mismatched SEC2 session keys".into(),
                    ));
                }
                let persisted = DeviceSecurityConfig::from_blob(&store.borrow().config_blob);
                if !persisted.is_locked() || persisted.encryption_key != cli_out.k_new {
                    return Err(ctx_err(
                        step,
                        ev,
                        "persisted SecurityConfig key does not match claimed k_new".into(),
                    ));
                }
                if let Some(old_k) = prev_key {
                    if old_k == persisted.encryption_key {
                        return Err(ctx_err(
                            step,
                            ev,
                            "key rotation did not install a fresh encryption key".into(),
                        ));
                    }
                }
            }
            "commit_fail" => {
                let slot = target.expect("transport for commit_fail");
                let before_blob = store.borrow().config_blob.clone();
                let (outcome, reply) = slot
                    .finish_suspended_confirm(Err(ControlCommitError::Failed))
                    .map_err(|m| ctx_err(step, ev, m))?;
                if !matches!(
                    outcome,
                    LiveSec2Outcome::CommitFailed(Sec2CommitError::Commit(
                        ControlCommitError::Failed
                    ))
                ) || reply.is_some()
                {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!("expected CommitFailed(Failed) with no reply, got {outcome:?}"),
                    ));
                }
                if store.borrow().config_blob != before_blob {
                    return Err(ctx_err(
                        step,
                        ev,
                        "failed commit mutated persisted SecurityConfig!".into(),
                    ));
                }
                slot.client = None;
            }
            "claim_abort" => {
                let slot = target.expect("transport for claim_abort");
                let (outcome, _reply) = slot.run_sync_step(wire::OD_SEC2_CLAIM_ABORT as u8, &[]);
                if !matches!(outcome, LiveSec2Outcome::Replied) {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!("expected Replied on CLAIM_ABORT, got {outcome:?}"),
                    ));
                }
                slot.client = None;
            }
            "disconnect_abort" => {
                let slot = target.expect("transport for disconnect_abort");
                let before_blob = store.borrow().config_blob.clone();
                let (outcome, reply) = slot
                    .finish_suspended_confirm(Err(ControlCommitError::Failed))
                    .map_err(|m| ctx_err(step, ev, m))?;
                if !matches!(outcome, LiveSec2Outcome::CommitFailed(_)) || reply.is_some() {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!("disconnect_abort expected CommitFailed, got {outcome:?}"),
                    ));
                }
                slot.sec2.as_mut().expect("sec2").on_disconnect();
                slot.client = None;
                if store.borrow().config_blob != before_blob {
                    return Err(ctx_err(
                        step,
                        ev,
                        "disconnect_abort mutated persisted config".into(),
                    ));
                }
            }
            "disconnect_idle" => {
                let slot = target.expect("transport for disconnect_idle");
                slot.sec2.as_mut().expect("sec2").on_disconnect();
                slot.client = None;
            }
            "stale_consume" | "stale_release" => {
                let before_gen = BOARD_CLAIM_WINDOW.active_generation();
                let before_rem = BOARD_CLAIM_WINDOW.remaining_s();
                let tok = curr.stale_token;
                if ev == "stale_consume" {
                    BOARD_CLAIM_WINDOW.consume_reservation(tok);
                } else {
                    BOARD_CLAIM_WINDOW.release_reservation(tok);
                }
                if BOARD_CLAIM_WINDOW.active_generation() != before_gen
                    || BOARD_CLAIM_WINDOW.remaining_s() != before_rem
                {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!(
                            "stale token {tok} mutated ClaimWindow (gen {:?}->{:?}, rem {}->{})",
                            before_gen,
                            BOARD_CLAIM_WINDOW.active_generation(),
                            before_rem,
                            BOARD_CLAIM_WINDOW.remaining_s()
                        ),
                    ));
                }
            }
            "unclaim" => {
                store.borrow_mut().config_blob.clear();
                if let Some(s) = ble.sec2.as_mut() {
                    s.on_disconnect();
                }
                if let Some(s) = ip.sec2.as_mut() {
                    s.on_disconnect();
                }
                ble.client = None;
                ip.client = None;
            }
            other => {
                return Err(ctx_err(
                    step,
                    ev,
                    format!("unhandled model event {other:?}"),
                ));
            }
        }

        // Cross-check production state against Quint model after EVERY step.
        let expected_active_gen = if curr.win_deadline > 0 && curr.clock < curr.win_deadline {
            Some(curr.win_gen)
        } else {
            None
        };
        if BOARD_CLAIM_WINDOW.active_generation() != expected_active_gen {
            return Err(ctx_err(
                step,
                ev,
                format!(
                    "ClaimWindow active_generation {:?} != model {:?}",
                    BOARD_CLAIM_WINDOW.active_generation(),
                    expected_active_gen
                ),
            ));
        }
        let persisted_locked =
            DeviceSecurityConfig::from_blob(&store.borrow().config_blob).is_locked();
        if persisted_locked != curr.claimed {
            return Err(ctx_err(
                step,
                ev,
                format!(
                    "persisted is_locked()={persisted_locked} != model claimed={}",
                    curr.claimed
                ),
            ));
        }
        if let Some(ble_active) = ble.is_active_session() {
            if ble_active != curr.ble.session_active {
                return Err(ctx_err(
                    step,
                    ev,
                    format!(
                        "BLE LiveSec2Session::is_active()={ble_active} != model {}",
                        curr.ble.session_active
                    ),
                ));
            }
        }
        if let Some(ip_active) = ip.is_active_session() {
            if ip_active != curr.ip.session_active {
                return Err(ctx_err(
                    step,
                    ev,
                    format!(
                        "IP LiveSec2Session::is_active()={ip_active} != model {}",
                        curr.ip.session_active
                    ),
                ));
            }
        }
    }

    Ok(())
}

// ---- Tests ----

#[test]
fn replay_all_named_sec2_claim_witnesses() {
    let _guard = REPLAY_SERIALIZER.lock().unwrap_or_else(|e| e.into_inner());
    let Some((witnesses_dir, _)) = ensure_quint_fixtures() else {
        return;
    };

    for witness in OBSERVATIONS {
        let path = witnesses_dir.join(format!("{witness}.itf.json"));
        let states = parse_itf_trace(&path);
        assert!(
            states.len() >= 2,
            "witness {witness} must contain at least one transition"
        );
        replay_trace(witness, &states).unwrap_or_else(|e| panic!("{e}"));
    }
}

#[test]
fn replay_250_seeded_sec2_claim_traces() {
    let _guard = REPLAY_SERIALIZER.lock().unwrap_or_else(|e| e.into_inner());
    let Some((_, traces_dir)) = ensure_quint_fixtures() else {
        return;
    };

    let mut total_steps = 0usize;
    let mut commits_seen = 0usize;
    let mut busy_rejects_seen = 0usize;
    let mut expiry_rejects_seen = 0usize;
    let mut unauth_rejects_seen = 0usize;
    let mut disconnect_aborts_seen = 0usize;
    let mut stale_fences_seen = 0usize;

    for idx in 0..EXPECTED_TRACE_COUNT {
        let name = format!("trace_{idx}");
        let path = traces_dir.join(format!("{name}.itf.json"));
        let states = parse_itf_trace(&path);
        total_steps += states.len().saturating_sub(1);
        for st in &states {
            match st.event.as_str() {
                "commit_ok" => commits_seen += 1,
                "claim_confirm_busy" => busy_rejects_seen += 1,
                "disconnect_abort" => disconnect_aborts_seen += 1,
                "stale_consume" | "stale_release" => stale_fences_seen += 1,
                _ => {}
            }
        }
        if let Some(last) = states.last() {
            if last.had_expiry_reject {
                expiry_rejects_seen += 1;
            }
            if last.had_unauthorized_reject {
                unauth_rejects_seen += 1;
            }
        }
        replay_trace(&name, &states).unwrap_or_else(|e| panic!("{e}"));
    }

    assert!(total_steps > 500, "expected >500 replayed steps");
    assert!(
        commits_seen > 0,
        "expected at least one durable claim commit"
    );
    assert!(
        expiry_rejects_seen > 0,
        "expected at least one expiry rejection across 250 traces"
    );
    assert!(
        unauth_rejects_seen > 0,
        "expected at least one unauthorized locked rejection across 250 traces"
    );
    eprintln!(
        "replayed {EXPECTED_TRACE_COUNT} SEC2 claim traces ({total_steps} steps): commits={commits_seen}, busy={busy_rejects_seen}, expiry={expiry_rejects_seen}, unauth={unauth_rejects_seen}, disconnect_aborts={disconnect_aborts_seen}, stale_fences={stale_fences_seen}"
    );
}
