//! Replay Quint ITF traces (`specs/ota.qnt`) directly against the real
//! `od_device::ota` production state machines:
//! - `od_device::ota::OtaSlotGuard` / `OtaSlotLease` (plus `LocalOtaSlotGuard` / `LocalOtaSlotLease`)
//! - `od_device::ota::OtaEraseRequest` / `OtaEraseResponse::matches`
//! - `od_device::ota::OtaReceiver` (`ota-rodie`) + `od_ota::wire` framing
//! - `od_device::ota::OtaSink` (`finish`, `finish_staged`, `mark_staged_pending`,
//!   `confirm_running_image`, `image_boot_state`, `erase_staged`, `abort`)
//! - `od_device::ota::OtaBootState` / `OtaConfirmOutcome` / `confirm_ota_with_retries`
//!
//! Generates (and caches by spec SHA-256 digest under `target/ota-itf/` or
//! `OD_OTA_ITF_CACHE_DIR`) using a local `quint` binary on `PATH` or pinned
//! `@informalsystems/quint@0.35.0` via `npx`:
//! 1. All 8 named observation witnesses (`CompetingTransportBusy`,
//!    `StaleEraseDiscarded`, `PowerLossMidStageSafe`, `RodieUpgradeConfirmed`,
//!    `SmpUpgradeConfirmed`, `TrialRollbackRevert`, `ConfirmAfterTransientRetry`,
//!    `RevertBlocksNewOta`).
//! 2. 250 seeded simulation traces (`seed = 42`, `--max-steps=45`, `--n-traces=250`).
//!
//! Offline / CI behavior:
//! - If valid pre-cached traces exist under `OD_OTA_ITF_CACHE_DIR` (or `target/ota-itf/`),
//!   they are replayed directly with zero external process calls.
//! - Otherwise, a local `quint` binary is preferred over `npx` so offline environments with
//!   Quint installed work without npm access.
//! - If neither pre-cached traces nor a runnable Quint binary is available, the tests skip
//!   cleanly with a diagnostic note unless `OD_REQUIRE_QUINT=1` is set.

use std::cell::RefCell;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::process::Command;
use std::sync::OnceLock;
use std::task::{Context, Poll, Waker};

use od_crypto_rust::sha256::Sha256 as DeviceSha256;
use od_device::ota::{
    confirm_ota_with_retries, LocalOtaSlotGuard, LocalOtaSlotLease, OtaAction, OtaBootState,
    OtaConfirmOutcome, OtaEraseRequest, OtaEraseResponse, OtaReceiver, OtaSink, OtaSlotGuard,
    OtaSlotLease, OTA_CONFIRM_MAX_ATTEMPTS,
};
use od_ota::sha256::{OtaHasher, SHA256_LEN};
use od_ota::wire::{
    decode_reply, encode_abort, encode_data, encode_finish, encode_start, OtaErrorCode, OtaReply,
    OtaStartRequest, OtaTarget, CMD_OTA_START,
};
use od_proto::direct_receiver::NoInflater;
use serde_json::Value;
use sha2::{Digest, Sha256};

const QUINT_PKG: &str = "@informalsystems/quint@0.35.0";
const SEED: u64 = 42;
const MAX_STEPS: usize = 45;
const EXPECTED_TRACE_COUNT: usize = 250;

const TAG_NONE: u8 = 0;
const TAG_BLE: u8 = 1;
const TAG_IP: u8 = 2;

const MODE_RODIE: i64 = 1;

const IMG_FACTORY: u8 = 1;
const IMG_BLE: u8 = 2;
const IMG_IP: u8 = 3;

const SECTORS: usize = 2;
const SECTOR_SIZE: usize = 64;
const IMAGE_LEN: usize = SECTORS * SECTOR_SIZE;

const OBSERVATIONS: [&str; 8] = [
    "CompetingTransportBusy",
    "StaleEraseDiscarded",
    "PowerLossMidStageSafe",
    "RodieUpgradeConfirmed",
    "SmpUpgradeConfirmed",
    "TrialRollbackRevert",
    "ConfirmAfterTransientRetry",
    "RevertBlocksNewOta",
];

// ---- Minimal sync future poller ----

fn block_on<F: Future>(fut: F) -> F::Output {
    let mut fut = pin!(fut);
    let mut cx = Context::from_waker(Waker::noop());
    match fut.as_mut().poll(&mut cx) {
        Poll::Ready(v) => v,
        Poll::Pending => panic!("sync replay future returned Pending"),
    }
}

fn image_bytes_for(img: u8) -> [u8; IMAGE_LEN] {
    let fill = match img {
        IMG_FACTORY => 0x11,
        IMG_BLE => 0x22,
        IMG_IP => 0x33,
        _ => 0x00,
    };
    let mut buf = [fill; IMAGE_LEN];
    buf[0] = img;
    buf[SECTOR_SIZE] = img.wrapping_add(0x40);
    buf
}

fn image_sha256(bytes: &[u8]) -> [u8; SHA256_LEN] {
    let mut h = DeviceSha256::new();
    h.update(bytes);
    OtaHasher::finalize(&mut h)
}

// ---- ITF JSON parsing ----

#[derive(Clone, Debug, PartialEq, Eq)]
struct ModelEraseReq {
    valid: bool,
    gen: u32,
    offset: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ModelEraseRes {
    valid: bool,
    gen: u32,
    offset: u32,
    ok: bool,
}

#[derive(Clone, Debug)]
struct ModelState {
    index: usize,
    slot_owner: u8,
    slot_gen: u32,
    session_mode: i64,
    session_img: u8,
    written_sectors: u32,
    erased_sectors: u32,
    erase_pending: bool,
    erase_req: ModelEraseReq,
    erase_res: ModelEraseRes,
    boot_state: String,
    active_img: u8,
    dfu_img: u8,
    dfu_complete: bool,
    staged_ready: bool,
    reboots: u32,
    confirm_attempts: u32,
    last_confirm_outcome: String,
    event: String,
    last_tag: u8,
    last_mode: i64,
    last_gen: u32,
    last_offset: u32,
    dual_owner_violation: bool,
    stale_erase_violation: bool,
    rollback_clobber_violation: bool,
    unverified_boot_violation: bool,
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

fn parse_u8(v: &Value) -> u8 {
    u8::try_from(parse_bigint(v)).expect("u8 field")
}

fn parse_u32(v: &Value) -> u32 {
    u32::try_from(parse_bigint(v)).expect("u32 field")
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
                slot_owner: parse_u8(&s["slotOwner"]),
                slot_gen: parse_u32(&s["slotGen"]),
                session_mode: parse_bigint(&s["sessionMode"]),
                session_img: parse_u8(&s["sessionImg"]),
                written_sectors: parse_u32(&s["writtenSectors"]),
                erased_sectors: parse_u32(&s["erasedSectors"]),
                erase_pending: s["erasePending"].as_bool().expect("erasePending"),
                erase_req: ModelEraseReq {
                    valid: s["eraseReq"]["valid"].as_bool().expect("eraseReq.valid"),
                    gen: parse_u32(&s["eraseReq"]["gen"]),
                    offset: parse_u32(&s["eraseReq"]["offset"]),
                },
                erase_res: ModelEraseRes {
                    valid: s["eraseRes"]["valid"].as_bool().expect("eraseRes.valid"),
                    gen: parse_u32(&s["eraseRes"]["gen"]),
                    offset: parse_u32(&s["eraseRes"]["offset"]),
                    ok: s["eraseRes"]["ok"].as_bool().expect("eraseRes.ok"),
                },
                boot_state: s["bootState"].as_str().expect("bootState").to_owned(),
                active_img: parse_u8(&s["activeImg"]),
                dfu_img: parse_u8(&s["dfuImg"]),
                dfu_complete: s["dfuComplete"].as_bool().expect("dfuComplete"),
                staged_ready: s["stagedReady"].as_bool().expect("stagedReady"),
                reboots: parse_u32(&s["reboots"]),
                confirm_attempts: parse_u32(&s["confirmAttempts"]),
                last_confirm_outcome: s["lastConfirmOutcome"]
                    .as_str()
                    .expect("lastConfirmOutcome")
                    .to_owned(),
                event: s["event"].as_str().expect("event").to_owned(),
                last_tag: parse_u8(&s["lastTag"]),
                last_mode: parse_bigint(&s["lastMode"]),
                last_gen: parse_u32(&s["lastGen"]),
                last_offset: parse_u32(&s["lastOffset"]),
                dual_owner_violation: s["dualOwnerViolation"]
                    .as_bool()
                    .expect("dualOwnerViolation"),
                stale_erase_violation: s["staleEraseViolation"]
                    .as_bool()
                    .expect("staleEraseViolation"),
                rollback_clobber_violation: s["rollbackClobberViolation"]
                    .as_bool()
                    .expect("rollbackClobberViolation"),
                unverified_boot_violation: s["unverifiedBootViolation"]
                    .as_bool()
                    .expect("unverifiedBootViolation"),
            }
        })
        .collect()
}

// ---- Fixture generation / SHA-256 caching ----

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
    let bytes = fs::read(root.join("specs/ota.qnt")).expect("read specs/ota.qnt");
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
        let base_dir = std::env::var_os("OD_OTA_ITF_CACHE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| root.join("target/ota-itf"));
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

        let spec = root.join("specs/ota.qnt");

        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(OBSERVATIONS.len() + 1);
            for witness in OBSERVATIONS {
                let runner = runner.clone();
                let root = &root;
                let spec = &spec;
                let witnesses_dir = &witnesses_dir;
                handles.push(scope.spawn(move || {
                    let out_file = witnesses_dir.join(format!("{witness}.itf.json"));
                    let status = runner
                        .command(root)
                        .args([
                            "run",
                            spec.to_str().expect("utf8 spec path"),
                            "--backend=typescript",
                            &format!("--seed={SEED}"),
                            &format!("--max-steps={MAX_STEPS}"),
                            "--max-samples=20000",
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
                }));
            }

            {
                let runner = runner.clone();
                let root = &root;
                let spec = &spec;
                let traces_dir = &traces_dir;
                handles.push(scope.spawn(move || {
                    let pattern = traces_dir.join("trace_{seq}.itf.json");
                    let output = runner
                        .command(root)
                        .args([
                            "run",
                            spec.to_str().expect("utf8 spec path"),
                            "--backend=typescript",
                            &format!("--seed={SEED}"),
                            &format!("--max-steps={MAX_STEPS}"),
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
                }));
            }

            for h in handles {
                h.join().expect("quint fixture generator thread panicked");
            }
        });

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
                "note: skipping OTA Quint ITF replay ({reason}); install `quint`, pre-populate target/ota-itf, or set OD_OTA_ITF_CACHE_DIR (set OD_REQUIRE_QUINT=1 to fail hard)"
            );
            None
        }
    }
}

// ---- Production-backed dual-slot flash & OtaSink adapter ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FlashBootState {
    Boot,
    Swap,
    Revert,
}

impl FlashBootState {
    fn to_ota_boot_state(self) -> OtaBootState {
        match self {
            Self::Boot => OtaBootState {
                active_confirmed: true,
                active_pending_verify: false,
                inactive_pending: false,
            },
            Self::Swap => OtaBootState {
                active_confirmed: true,
                active_pending_verify: false,
                inactive_pending: true,
            },
            Self::Revert => OtaBootState {
                active_confirmed: false,
                active_pending_verify: true,
                inactive_pending: false,
            },
        }
    }

    fn from_model(s: &str) -> Self {
        match s {
            "boot" => Self::Boot,
            "swap" => Self::Swap,
            "revert" => Self::Revert,
            other => panic!("unknown bootState {other:?}"),
        }
    }
}

struct SharedFlashHardware {
    boot_state: FlashBootState,
    active_slot: [u8; IMAGE_LEN],
    dfu_slot: [u8; IMAGE_LEN],
    dfu_complete: bool,
    staged_ready: bool,
    erase_request: Option<OtaEraseRequest>,
    erase_result: Option<OtaEraseResponse>,
    fail_next_confirm: bool,
}

impl SharedFlashHardware {
    fn new() -> Self {
        Self {
            boot_state: FlashBootState::Boot,
            active_slot: image_bytes_for(IMG_FACTORY),
            dfu_slot: [0xFF; IMAGE_LEN],
            dfu_complete: false,
            staged_ready: false,
            erase_request: None,
            erase_result: None,
            fail_next_confirm: false,
        }
    }

    fn reboot(&mut self) {
        self.erase_request = None;
        self.erase_result = None;
        self.staged_ready = false;
        self.fail_next_confirm = false;
        match self.boot_state {
            FlashBootState::Swap => {
                assert!(
                    self.dfu_complete,
                    "bootloader must never swap an incomplete DFU slot"
                );
                core::mem::swap(&mut self.active_slot, &mut self.dfu_slot);
                self.dfu_complete = true;
                self.boot_state = FlashBootState::Revert;
            }
            FlashBootState::Revert => {
                assert!(
                    self.dfu_complete,
                    "bootloader rollback slot must remain intact while in Revert"
                );
                core::mem::swap(&mut self.active_slot, &mut self.dfu_slot);
                self.dfu_complete = true;
                self.boot_state = FlashBootState::Boot;
            }
            FlashBootState::Boot => {}
        }
    }
}

/// Real `OtaSink` backed by `od_device::ota::{OtaSlotGuard, OtaSlotLease,
/// LocalOtaSlotGuard, LocalOtaSlotLease, OtaEraseRequest, OtaEraseResponse,
/// OtaBootState, OtaConfirmOutcome, confirm_ota_with_retries}`.
struct ReplayOtaSink<'a> {
    guard: &'a OtaSlotGuard,
    local_guard: &'a LocalOtaSlotGuard,
    hw: &'a RefCell<SharedFlashHardware>,
    tag: u8,
    active_lease: Option<OtaSlotLease<'a>>,
    active_local_lease: Option<LocalOtaSlotLease<'a>>,
    written_len: u32,
    image_len: u32,
    erased_sectors: u32,
    erase_pending: bool,
    hasher: DeviceSha256,
}

impl<'a> ReplayOtaSink<'a> {
    fn new(
        guard: &'a OtaSlotGuard,
        local_guard: &'a LocalOtaSlotGuard,
        hw: &'a RefCell<SharedFlashHardware>,
        tag: u8,
    ) -> Self {
        Self {
            guard,
            local_guard,
            hw,
            tag,
            active_lease: None,
            active_local_lease: None,
            written_len: 0,
            image_len: 0,
            erased_sectors: 0,
            erase_pending: false,
            hasher: DeviceSha256::new(),
        }
    }

    fn reset_volatile_on_reboot(&mut self) {
        self.active_lease = None;
        self.active_local_lease = None;
        self.written_len = 0;
        self.image_len = 0;
        self.erased_sectors = 0;
        self.erase_pending = false;
    }

    fn cancel_drop_lease(&mut self) {
        // Models async future cancellation: RAII Drop immediately frees the slot
        // while leaving `erase_request` / `erase_result` intact on the channel.
        self.active_lease = None;
        self.active_local_lease = None;
        self.written_len = 0;
        self.image_len = 0;
        self.erased_sectors = 0;
        self.erase_pending = false;
    }

    fn consume_erase_result(&mut self) -> Result<bool, OtaErrorCode> {
        let lease = self.active_lease.as_ref().ok_or(OtaErrorCode::BadState)?;
        let local_lease = self
            .active_local_lease
            .as_ref()
            .ok_or(OtaErrorCode::BadState)?;
        let resp = self
            .hw
            .borrow_mut()
            .erase_result
            .take()
            .ok_or(OtaErrorCode::BadState)?;
        let expected_offset = self.erased_sectors * (SECTOR_SIZE as u32);
        let matched = lease.match_erase_response(resp, expected_offset);
        let local_matched = local_lease.match_erase_response(resp, expected_offset);
        assert_eq!(
            matched, local_matched,
            "OtaSlotLease and LocalOtaSlotLease must agree on match_erase_response"
        );
        match matched {
            None => Ok(false), // Stale completion discarded.
            Some(Ok(())) => {
                self.erase_pending = false;
                self.erased_sectors += 1;
                Ok(true)
            }
            Some(Err(code)) => {
                self.erase_pending = false;
                self.written_len = 0;
                self.image_len = 0;
                self.erased_sectors = 0;
                self.active_lease = None;
                self.active_local_lease = None;
                Err(code)
            }
        }
    }
}

impl OtaSink for ReplayOtaSink<'_> {
    fn target(&self) -> Option<OtaTarget> {
        Some(OtaTarget::Nrf52840)
    }

    fn slot_size(&self) -> u32 {
        IMAGE_LEN as u32
    }

    fn ota_hasher(&mut self) -> &mut dyn OtaHasher {
        &mut self.hasher
    }

    async fn begin(&mut self, total_len: u32) -> Result<(), OtaErrorCode> {
        if total_len == 0 || total_len > self.slot_size() {
            return Err(OtaErrorCode::ImageTooLarge);
        }
        let lease = self
            .guard
            .try_acquire_lease(self.tag)
            .ok_or(OtaErrorCode::Busy)?;
        let local_lease = self
            .local_guard
            .try_acquire_lease(self.tag)
            .expect("LocalOtaSlotGuard must mirror OtaSlotGuard");
        assert_eq!(lease.generation(), local_lease.generation());

        let mut hw = self.hw.borrow_mut();
        if hw.boot_state != FlashBootState::Boot {
            // Early return drops `lease` and `local_lease` via RAII Drop!
            return Err(OtaErrorCode::BadState);
        }

        hw.dfu_slot.fill(0xFF);
        hw.dfu_complete = false;
        hw.staged_ready = false;
        hw.erase_request = Some(lease.erase_request(0));

        self.active_lease = Some(lease);
        self.active_local_lease = Some(local_lease);
        self.written_len = 0;
        self.image_len = total_len;
        self.erased_sectors = 0;
        self.erase_pending = true;
        Ok(())
    }

    async fn write_chunk(
        &mut self,
        offset: u32,
        data: &[u8],
        _stage: &mut [u8],
    ) -> Result<(), OtaErrorCode> {
        let lease = self.active_lease.as_ref().ok_or(OtaErrorCode::BadState)?;
        if offset != self.written_len || data.len() != SECTOR_SIZE {
            return Err(OtaErrorCode::BadState);
        }
        let sector_idx = offset / (SECTOR_SIZE as u32);
        if self.erased_sectors <= sector_idx {
            return Err(OtaErrorCode::BadState);
        }
        let mut hw = self.hw.borrow_mut();
        assert_ne!(
            hw.boot_state,
            FlashBootState::Revert,
            "must never write DFU slot while running unconfirmed Revert image"
        );
        let start = offset as usize;
        hw.dfu_slot[start..start + data.len()].copy_from_slice(data);
        self.written_len += data.len() as u32;

        let next_sector = self.written_len / (SECTOR_SIZE as u32);
        if (next_sector as usize) < SECTORS
            && (self.erased_sectors as usize) < SECTORS
            && !self.erase_pending
        {
            self.erase_pending = true;
            hw.erase_request =
                Some(lease.erase_request(self.erased_sectors * (SECTOR_SIZE as u32)));
        }
        Ok(())
    }

    async fn finish(&mut self, stage: &mut [u8]) -> Result<(), OtaErrorCode> {
        self.finish_staged(stage).await?;
        self.mark_staged_pending().await
    }

    async fn finish_staged(&mut self, _stage: &mut [u8]) -> Result<(), OtaErrorCode> {
        if self.image_len == 0 || self.written_len != self.image_len || self.erase_pending {
            return Err(OtaErrorCode::LengthMismatch);
        }
        let mut hw = self.hw.borrow_mut();
        hw.dfu_complete = true;
        hw.staged_ready = true;
        self.written_len = 0;
        self.image_len = 0;
        self.erased_sectors = 0;
        self.active_lease = None;
        self.active_local_lease = None;
        Ok(())
    }

    async fn mark_staged_pending(&mut self) -> Result<(), OtaErrorCode> {
        let mut hw = self.hw.borrow_mut();
        if !hw.staged_ready || !hw.dfu_complete || hw.boot_state != FlashBootState::Boot {
            return Err(OtaErrorCode::BadState);
        }
        hw.boot_state = FlashBootState::Swap;
        Ok(())
    }

    async fn confirm_running_image(&mut self) -> Result<OtaConfirmOutcome, OtaErrorCode> {
        let mut hw = self.hw.borrow_mut();
        let outcome = confirm_ota_with_retries(1, || match hw.boot_state {
            FlashBootState::Boot => OtaConfirmOutcome::AlreadyValid,
            FlashBootState::Revert => {
                if hw.fail_next_confirm {
                    hw.fail_next_confirm = false;
                    OtaConfirmOutcome::Failed
                } else {
                    hw.boot_state = FlashBootState::Boot;
                    OtaConfirmOutcome::Confirmed
                }
            }
            FlashBootState::Swap => OtaConfirmOutcome::Failed,
        });
        Ok(outcome)
    }

    async fn image_boot_state(&mut self) -> Result<OtaBootState, OtaErrorCode> {
        Ok(self.hw.borrow().boot_state.to_ota_boot_state())
    }

    async fn erase_staged(&mut self) -> Result<(), OtaErrorCode> {
        let _temp_lease = if self.active_lease.is_none() {
            let l = self
                .guard
                .try_acquire_lease(self.tag)
                .ok_or(OtaErrorCode::Busy)?;
            let ll = self
                .local_guard
                .try_acquire_lease(self.tag)
                .expect("LocalOtaSlotGuard mirrors OtaSlotGuard");
            Some((l, ll))
        } else {
            None
        };
        let mut hw = self.hw.borrow_mut();
        match hw.boot_state {
            FlashBootState::Revert => return Err(OtaErrorCode::BadState),
            FlashBootState::Swap => hw.boot_state = FlashBootState::Boot,
            FlashBootState::Boot => {}
        }
        hw.dfu_slot.fill(0xFF);
        hw.dfu_complete = false;
        hw.staged_ready = false;
        self.written_len = 0;
        self.image_len = 0;
        self.erased_sectors = 0;
        self.erase_pending = false;
        self.active_lease = None;
        self.active_local_lease = None;
        Ok(())
    }

    async fn abort(&mut self) {
        self.written_len = 0;
        self.image_len = 0;
        self.erased_sectors = 0;
        self.erase_pending = false;
        self.active_lease = None;
        self.active_local_lease = None;
    }
}

// ---- Replay engine ----

fn is_stutter(prev: &ModelState, curr: &ModelState) -> bool {
    prev.event == curr.event
        && prev.slot_owner == curr.slot_owner
        && prev.slot_gen == curr.slot_gen
        && prev.session_mode == curr.session_mode
        && prev.written_sectors == curr.written_sectors
        && prev.erased_sectors == curr.erased_sectors
        && prev.erase_pending == curr.erase_pending
        && prev.erase_req == curr.erase_req
        && prev.erase_res == curr.erase_res
        && prev.boot_state == curr.boot_state
        && prev.active_img == curr.active_img
        && prev.dfu_img == curr.dfu_img
        && prev.dfu_complete == curr.dfu_complete
        && prev.staged_ready == curr.staged_ready
        && prev.reboots == curr.reboots
        && prev.confirm_attempts == curr.confirm_attempts
        && prev.last_confirm_outcome == curr.last_confirm_outcome
}

fn replay_trace(trace_name: &str, states: &[ModelState]) -> Result<(), String> {
    assert!(!states.is_empty(), "{trace_name}: empty trace");
    let ctx_err = |step: usize, ev: &str, msg: String| -> String {
        format!("seed={SEED} trace={trace_name} step={step} event={ev:?}: {msg}")
    };

    let guard = OtaSlotGuard::new();
    let local_guard = LocalOtaSlotGuard::new();
    let hw = RefCell::new(SharedFlashHardware::new());

    let mut ble_sink = ReplayOtaSink::new(&guard, &local_guard, &hw, TAG_BLE);
    let mut ip_sink = ReplayOtaSink::new(&guard, &local_guard, &hw, TAG_IP);
    let mut ble_rx = OtaReceiver::default();
    let mut ip_rx = OtaReceiver::default();
    let mut inflater = NoInflater;
    let mut stage = [0u8; SECTOR_SIZE];
    let mut cmd_buf = [0u8; 128];
    let mut reply_buf = [0u8; 64];

    for i in 1..states.len() {
        let prev = &states[i - 1];
        let curr = &states[i];
        if is_stutter(prev, curr) {
            continue;
        }

        let step = curr.index;
        let ev = curr.event.as_str();

        if curr.dual_owner_violation
            || curr.stale_erase_violation
            || curr.rollback_clobber_violation
            || curr.unverified_boot_violation
        {
            return Err(ctx_err(step, ev, "model violation flag became true".into()));
        }

        let select_transport = |tag: u8| -> bool {
            match tag {
                TAG_BLE => true,
                TAG_IP => false,
                other => panic!("unexpected transport tag {other}"),
            }
        };

        match ev {
            "begin_ok" => {
                let is_ble = select_transport(curr.last_tag);
                let (sink, rx) = if is_ble {
                    (&mut ble_sink, &mut ble_rx)
                } else {
                    (&mut ip_sink, &mut ip_rx)
                };
                if curr.last_mode == MODE_RODIE {
                    let img = image_bytes_for(curr.session_img);
                    let req = OtaStartRequest {
                        total_len: IMAGE_LEN as u32,
                        sha256: image_sha256(&img),
                        flags: 0,
                        target: OtaTarget::Nrf52840,
                    };
                    let n = encode_start(&req, &mut cmd_buf).unwrap();
                    let act = block_on(rx.handle_frame(
                        &cmd_buf[..n],
                        sink,
                        &mut inflater,
                        &mut stage,
                        true,
                        &mut reply_buf,
                    ));
                    let OtaAction::Reply(rlen) = act else {
                        return Err(ctx_err(step, ev, format!("expected Ready, got {act:?}")));
                    };
                    if !matches!(decode_reply(&reply_buf[..rlen]), Ok(OtaReply::Ready(_))) {
                        return Err(ctx_err(step, ev, "expected OtaReply::Ready".into()));
                    }
                    if !rx.is_active() {
                        return Err(ctx_err(step, ev, "OtaReceiver should be active".into()));
                    }
                } else {
                    block_on(sink.begin(IMAGE_LEN as u32))
                        .map_err(|e| ctx_err(step, ev, format!("SMP begin failed: {e:?}")))?;
                }
                let lease_gen = sink
                    .active_lease
                    .as_ref()
                    .map(OtaSlotLease::generation)
                    .unwrap_or(0);
                if lease_gen != curr.slot_gen
                    || !guard.is_owned_by(curr.last_tag, curr.slot_gen)
                    || !local_guard.is_owned_by(curr.last_tag, curr.slot_gen)
                {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!(
                            "slot guard mismatch: lease_gen={lease_gen}, model slot_gen={}",
                            curr.slot_gen
                        ),
                    ));
                }
            }

            "begin_busy" => {
                // Competing transport attempts begin while slot is already owned.
                let is_ble = select_transport(curr.last_tag);
                let (sink, rx) = if is_ble {
                    (&mut ble_sink, &mut ble_rx)
                } else {
                    (&mut ip_sink, &mut ip_rx)
                };
                if curr.last_tag == prev.slot_owner {
                    // Same transport already owns slot; verify guard rejects a second acquire.
                    if guard.try_acquire_lease(curr.last_tag).is_some()
                        || local_guard.try_acquire_lease(curr.last_tag).is_some()
                    {
                        return Err(ctx_err(
                            step,
                            ev,
                            "guard allowed duplicate acquire for active owner".into(),
                        ));
                    }
                } else if curr.last_mode == MODE_RODIE {
                    let img = image_bytes_for(if is_ble { IMG_BLE } else { IMG_IP });
                    let req = OtaStartRequest {
                        total_len: IMAGE_LEN as u32,
                        sha256: image_sha256(&img),
                        flags: 0,
                        target: OtaTarget::Nrf52840,
                    };
                    let n = encode_start(&req, &mut cmd_buf).unwrap();
                    let act = block_on(rx.handle_frame(
                        &cmd_buf[..n],
                        sink,
                        &mut inflater,
                        &mut stage,
                        true,
                        &mut reply_buf,
                    ));
                    let OtaAction::Reply(rlen) = act else {
                        return Err(ctx_err(
                            step,
                            ev,
                            format!("expected Busy reply, got {act:?}"),
                        ));
                    };
                    if decode_reply(&reply_buf[..rlen])
                        != Ok(OtaReply::Error {
                            op_lo: CMD_OTA_START as u8,
                            code: OtaErrorCode::Busy,
                        })
                    {
                        return Err(ctx_err(
                            step,
                            ev,
                            format!("expected Busy error reply, got {:?}", &reply_buf[..rlen]),
                        ));
                    }
                    if rx.is_active() {
                        return Err(ctx_err(
                            step,
                            ev,
                            "competing OtaReceiver became active on Busy".into(),
                        ));
                    }
                } else {
                    let res = block_on(sink.begin(IMAGE_LEN as u32));
                    if res != Err(OtaErrorCode::Busy) {
                        return Err(ctx_err(
                            step,
                            ev,
                            format!("expected Err(Busy), got {res:?}"),
                        ));
                    }
                }
                if !guard.is_owned_by(prev.slot_owner, prev.slot_gen) {
                    return Err(ctx_err(
                        step,
                        ev,
                        "Busy rejection disturbed existing slot owner".into(),
                    ));
                }
            }

            "begin_bad_state" => {
                let is_ble = select_transport(curr.last_tag);
                let (sink, rx) = if is_ble {
                    (&mut ble_sink, &mut ble_rx)
                } else {
                    (&mut ip_sink, &mut ip_rx)
                };
                if curr.last_mode == MODE_RODIE {
                    let img = image_bytes_for(if is_ble { IMG_BLE } else { IMG_IP });
                    let req = OtaStartRequest {
                        total_len: IMAGE_LEN as u32,
                        sha256: image_sha256(&img),
                        flags: 0,
                        target: OtaTarget::Nrf52840,
                    };
                    let n = encode_start(&req, &mut cmd_buf).unwrap();
                    let act = block_on(rx.handle_frame(
                        &cmd_buf[..n],
                        sink,
                        &mut inflater,
                        &mut stage,
                        true,
                        &mut reply_buf,
                    ));
                    let OtaAction::Reply(rlen) = act else {
                        return Err(ctx_err(
                            step,
                            ev,
                            format!("expected BadState reply, got {act:?}"),
                        ));
                    };
                    if decode_reply(&reply_buf[..rlen])
                        != Ok(OtaReply::Error {
                            op_lo: CMD_OTA_START as u8,
                            code: OtaErrorCode::BadState,
                        })
                    {
                        return Err(ctx_err(step, ev, "expected BadState error reply".into()));
                    }
                    if rx.is_active() {
                        return Err(ctx_err(
                            step,
                            ev,
                            "OtaReceiver should not be active after BadState".into(),
                        ));
                    }
                } else {
                    let res = block_on(sink.begin(IMAGE_LEN as u32));
                    if res != Err(OtaErrorCode::BadState) {
                        return Err(ctx_err(
                            step,
                            ev,
                            format!("expected Err(BadState), got {res:?}"),
                        ));
                    }
                }
                // RAII Drop must have released the slot immediately.
                if guard.is_owned_by(curr.last_tag, curr.slot_gen)
                    || local_guard.is_owned_by(curr.last_tag, curr.slot_gen)
                {
                    return Err(ctx_err(
                        step,
                        ev,
                        "RAII lease leaked after BadState rejection".into(),
                    ));
                }
            }

            "worker_erase_ok" | "worker_erase_err" => {
                let mut hw_mut = hw.borrow_mut();
                let req = hw_mut
                    .erase_request
                    .take()
                    .ok_or_else(|| ctx_err(step, ev, "missing erase_request for worker".into()))?;
                let expected_offset = curr.last_offset * (SECTOR_SIZE as u32);
                if req.generation != curr.last_gen || req.offset != expected_offset {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!(
                            "erase_request mismatch: got ({}, {}), expected ({}, {})",
                            req.generation, req.offset, curr.last_gen, expected_offset
                        ),
                    ));
                }
                let ok = ev == "worker_erase_ok";
                hw_mut.erase_result = Some(OtaEraseResponse {
                    generation: req.generation,
                    offset: req.offset,
                    result: if ok {
                        Ok(())
                    } else {
                        Err(OtaErrorCode::FlashError)
                    },
                });
            }

            "stale_erase_discard" => {
                let sink = if select_transport(curr.slot_owner) {
                    &mut ble_sink
                } else {
                    &mut ip_sink
                };
                match sink.consume_erase_result() {
                    Ok(false) => {}
                    other => {
                        return Err(ctx_err(
                            step,
                            ev,
                            format!("expected stale erase discard Ok(false), got {other:?}"),
                        ));
                    }
                }
            }

            "erase_matched_ok" => {
                let sink = if select_transport(curr.slot_owner) {
                    &mut ble_sink
                } else {
                    &mut ip_sink
                };
                match sink.consume_erase_result() {
                    Ok(true) => {}
                    other => {
                        return Err(ctx_err(
                            step,
                            ev,
                            format!("expected matched erase Ok(true), got {other:?}"),
                        ));
                    }
                }
            }

            "erase_matched_err" => {
                let is_ble = select_transport(prev.slot_owner);
                let (sink, rx) = if is_ble {
                    (&mut ble_sink, &mut ble_rx)
                } else {
                    (&mut ip_sink, &mut ip_rx)
                };
                match sink.consume_erase_result() {
                    Err(OtaErrorCode::FlashError) => {
                        if prev.session_mode == MODE_RODIE {
                            block_on(rx.abort_if_active(sink));
                        }
                    }
                    other => {
                        return Err(ctx_err(
                            step,
                            ev,
                            format!("expected Err(FlashError), got {other:?}"),
                        ));
                    }
                }
            }

            "write_sector" => {
                let is_ble = select_transport(curr.slot_owner);
                let (sink, rx) = if is_ble {
                    (&mut ble_sink, &mut ble_rx)
                } else {
                    (&mut ip_sink, &mut ip_rx)
                };
                let sector_idx = curr.last_offset as usize;
                let img = image_bytes_for(curr.session_img);
                let chunk = &img[sector_idx * SECTOR_SIZE..(sector_idx + 1) * SECTOR_SIZE];
                if curr.session_mode == MODE_RODIE {
                    let n = encode_data(sector_idx as u8, chunk, &mut cmd_buf).unwrap();
                    let act = block_on(rx.handle_frame(
                        &cmd_buf[..n],
                        sink,
                        &mut inflater,
                        &mut stage,
                        true,
                        &mut reply_buf,
                    ));
                    if act != OtaAction::None {
                        return Err(ctx_err(
                            step,
                            ev,
                            format!(
                                "expected OtaAction::None for sector {sector_idx}, got {act:?}"
                            ),
                        ));
                    }
                } else {
                    block_on(sink.write_chunk(
                        (sector_idx * SECTOR_SIZE) as u32,
                        chunk,
                        &mut stage,
                    ))
                    .map_err(|e| ctx_err(step, ev, format!("SMP write_chunk failed: {e:?}")))?;
                }
            }

            "finish_rodie" => {
                let is_ble = select_transport(curr.last_tag);
                let (sink, rx) = if is_ble {
                    (&mut ble_sink, &mut ble_rx)
                } else {
                    (&mut ip_sink, &mut ip_rx)
                };
                let n = encode_finish(&mut cmd_buf).unwrap();
                let act = block_on(rx.handle_frame(
                    &cmd_buf[..n],
                    sink,
                    &mut inflater,
                    &mut stage,
                    true,
                    &mut reply_buf,
                ));
                let OtaAction::RebootAfterReply(rlen) = act else {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!("expected RebootAfterReply, got {act:?}"),
                    ));
                };
                if decode_reply(&reply_buf[..rlen]) != Ok(OtaReply::FinishOk) {
                    return Err(ctx_err(step, ev, "expected FinishOk reply".into()));
                }
                if rx.is_active() {
                    return Err(ctx_err(
                        step,
                        ev,
                        "OtaReceiver still active after finish".into(),
                    ));
                }
            }

            "finish_smp_staged" => {
                let sink = if select_transport(curr.last_tag) {
                    &mut ble_sink
                } else {
                    &mut ip_sink
                };
                block_on(sink.finish_staged(&mut stage))
                    .map_err(|e| ctx_err(step, ev, format!("finish_staged failed: {e:?}")))?;
                let boot = block_on(sink.image_boot_state()).unwrap();
                if boot.inactive_pending || !boot.active_confirmed {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!("finish_staged must NOT mark pending: {boot:?}"),
                    ));
                }
            }

            "smp_mark_pending" => {
                block_on(ble_sink.mark_staged_pending())
                    .map_err(|e| ctx_err(step, ev, format!("mark_staged_pending failed: {e:?}")))?;
                let boot = block_on(ble_sink.image_boot_state()).unwrap();
                if !boot.inactive_pending {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!("mark_staged_pending did not set inactive_pending: {boot:?}"),
                    ));
                }
            }

            "erase_staged_rejected_revert" => {
                let sink = if select_transport(curr.last_tag) {
                    &mut ble_sink
                } else {
                    &mut ip_sink
                };
                let res = block_on(sink.erase_staged());
                if res != Err(OtaErrorCode::BadState) {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!("expected BadState on erase_staged in Revert, got {res:?}"),
                    ));
                }
            }

            "erase_staged_ok" => {
                let sink = if select_transport(curr.last_tag) {
                    &mut ble_sink
                } else {
                    &mut ip_sink
                };
                block_on(sink.erase_staged())
                    .map_err(|e| ctx_err(step, ev, format!("erase_staged failed: {e:?}")))?;
            }

            "abort_clean" => {
                let is_ble = select_transport(curr.last_tag);
                let (sink, rx) = if is_ble {
                    (&mut ble_sink, &mut ble_rx)
                } else {
                    (&mut ip_sink, &mut ip_rx)
                };
                if prev.session_mode == MODE_RODIE {
                    let n = encode_abort(&mut cmd_buf).unwrap();
                    let act = block_on(rx.handle_frame(
                        &cmd_buf[..n],
                        sink,
                        &mut inflater,
                        &mut stage,
                        true,
                        &mut reply_buf,
                    ));
                    let OtaAction::Reply(rlen) = act else {
                        return Err(ctx_err(step, ev, format!("expected AbortOk, got {act:?}")));
                    };
                    if decode_reply(&reply_buf[..rlen]) != Ok(OtaReply::AbortOk) {
                        return Err(ctx_err(step, ev, "expected OtaReply::AbortOk".into()));
                    }
                } else {
                    block_on(sink.abort());
                }
            }

            "cancel_drop_lease" => {
                let is_ble = select_transport(curr.last_tag);
                let (sink, rx) = if is_ble {
                    (&mut ble_sink, &mut ble_rx)
                } else {
                    (&mut ip_sink, &mut ip_rx)
                };
                sink.cancel_drop_lease();
                if prev.session_mode == MODE_RODIE {
                    // Simulate cancelled future resetting receiver without touching channel signals.
                    *rx = OtaReceiver::default();
                }
            }

            "power_loss_mid_stage" | "reboot_boot" | "reboot_swap_trial" | "reboot_revert" => {
                ble_sink.reset_volatile_on_reboot();
                ip_sink.reset_volatile_on_reboot();
                ble_rx = OtaReceiver::default();
                ip_rx = OtaReceiver::default();
                hw.borrow_mut().reboot();
            }

            "confirm_already_valid" => {
                let out = block_on(ble_sink.confirm_running_image()).unwrap();
                if out != OtaConfirmOutcome::AlreadyValid || !out.is_settled() {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!("expected AlreadyValid, got {out:?}"),
                    ));
                }
            }

            "confirm_retry_fail" => {
                hw.borrow_mut().fail_next_confirm = true;
                let out = block_on(ble_sink.confirm_running_image()).unwrap();
                if out != OtaConfirmOutcome::Failed || out.is_settled() {
                    return Err(ctx_err(step, ev, format!("expected Failed, got {out:?}")));
                }
            }

            "confirm_ok" => {
                let out = block_on(ble_sink.confirm_running_image()).unwrap();
                if out != OtaConfirmOutcome::Confirmed || !out.is_settled() {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!("expected Confirmed, got {out:?}"),
                    ));
                }
            }

            other => {
                return Err(ctx_err(
                    step,
                    ev,
                    format!("unhandled model event {other:?}"),
                ));
            }
        }

        // Post-step cross-checks against production state:
        let expected_boot = FlashBootState::from_model(&curr.boot_state).to_ota_boot_state();
        let actual_boot = block_on(ble_sink.image_boot_state()).unwrap();
        if actual_boot != expected_boot {
            return Err(ctx_err(
                step,
                ev,
                format!(
                    "OtaBootState mismatch: actual={actual_boot:?}, expected={expected_boot:?}"
                ),
            ));
        }

        let expected_active = image_bytes_for(curr.active_img);
        if hw.borrow().active_slot != expected_active {
            return Err(ctx_err(
                step,
                ev,
                format!(
                    "active slot image mismatch: expected img {}, got first byte {}",
                    curr.active_img,
                    hw.borrow().active_slot[0]
                ),
            ));
        }

        if curr.slot_owner == TAG_NONE {
            if guard.is_owned_by(TAG_BLE, curr.slot_gen)
                || guard.is_owned_by(TAG_IP, curr.slot_gen)
                || local_guard.is_owned_by(TAG_BLE, curr.slot_gen)
                || local_guard.is_owned_by(TAG_IP, curr.slot_gen)
            {
                return Err(ctx_err(
                    step,
                    ev,
                    "slot guard still owned when model says slotOwner == 0".into(),
                ));
            }
        } else if !guard.is_owned_by(curr.slot_owner, curr.slot_gen)
            || !local_guard.is_owned_by(curr.slot_owner, curr.slot_gen)
        {
            return Err(ctx_err(
                step,
                ev,
                format!(
                    "slot guard not owned by ({}, {})",
                    curr.slot_owner, curr.slot_gen
                ),
            ));
        }
    }

    Ok(())
}

// ---- Test entry points ----

#[test]
fn replay_ota_quint_named_witnesses() {
    let Some((witnesses_dir, _)) = ensure_quint_fixtures() else {
        return;
    };

    for witness in OBSERVATIONS {
        let path = witnesses_dir.join(format!("{witness}.itf.json"));
        let states = parse_itf_trace(&path);
        replay_trace(witness, &states)
            .unwrap_or_else(|e| panic!("witness {witness} replay failed: {e}"));
    }

    // Also verify bounded retry helper directly for transient-failure -> Confirmed convergence.
    let mut attempts = 0u8;
    let outcome = confirm_ota_with_retries(OTA_CONFIRM_MAX_ATTEMPTS, || {
        attempts += 1;
        if attempts < 3 {
            OtaConfirmOutcome::Failed
        } else {
            OtaConfirmOutcome::Confirmed
        }
    });
    assert_eq!(outcome, OtaConfirmOutcome::Confirmed);
    assert_eq!(attempts, 3);
}

#[test]
fn replay_ota_quint_250_seeded_traces() {
    let Some((_, traces_dir)) = ensure_quint_fixtures() else {
        return;
    };

    let mut total_steps = 0usize;
    let mut saw_busy = false;
    let mut saw_stale_erase = false;
    let mut saw_power_loss = false;
    let mut saw_rodie_finish = false;
    let mut saw_smp_staged = false;
    let mut saw_revert = false;
    let mut saw_confirm = false;

    for i in 0..EXPECTED_TRACE_COUNT {
        let name = format!("trace_{i}");
        let path = traces_dir.join(format!("{name}.itf.json"));
        let states = parse_itf_trace(&path);
        total_steps += states.len().saturating_sub(1);
        for st in &states {
            match st.event.as_str() {
                "begin_busy" => saw_busy = true,
                "stale_erase_discard" => saw_stale_erase = true,
                "power_loss_mid_stage" => saw_power_loss = true,
                "finish_rodie" => saw_rodie_finish = true,
                "finish_smp_staged" => saw_smp_staged = true,
                "reboot_revert" => saw_revert = true,
                "confirm_ok" => saw_confirm = true,
                _ => {}
            }
        }
        replay_trace(&name, &states)
            .unwrap_or_else(|e| panic!("simulation {name} replay failed: {e}"));
    }

    assert!(total_steps > 0, "expected non-empty simulation steps");
    assert!(saw_busy, "250 traces should exercise competing Busy");
    assert!(
        saw_power_loss,
        "250 traces should exercise power-loss mid-stage"
    );
    assert!(
        saw_rodie_finish,
        "250 traces should exercise ota-rodie finish"
    );
    assert!(
        saw_smp_staged,
        "250 traces should exercise ota-smp finish_staged"
    );
    assert!(saw_revert, "250 traces should exercise rollback revert");
    assert!(saw_confirm, "250 traces should exercise confirm_ok");
    let _ = saw_stale_erase; // Guaranteed in named witness `StaleEraseDiscarded`.
}
