//! Replay Quint ITF traces (`specs/config_store.qnt`) directly against the real
//! `od_device::storage::PersistentConfigStore` over a simulated 3-sector
//! `NorFlashRegion` supporting crash / torn-write injection.
//!
//! Generates (and caches by spec SHA-256 digest under `target/config-store-itf/`
//! or `OD_CONFIG_STORE_ITF_CACHE_DIR`) using a local `quint` binary on `PATH` or
//! pinned `@informalsystems/quint@0.35.0` via `npx`:
//! 1. All 7 named observation witnesses (`CommitCrashRecovery`, `BootLoopRollback`,
//!    `RollbackConfirmedClean`, `DoubleFallbackToDefaults`,
//!    `CommittedNewConfigFencing`, `UnhealthyCommitBusy`, `HealthyReclaimAndAdvance`).
//! 2. 250 seeded simulation traces (`seed = 42`, `--max-steps=45`, `--n-traces=250`).
//!
//! Offline / CI behavior:
//! - If valid pre-cached traces exist under `target/config-store-itf/` (or
//!   `OD_CONFIG_STORE_ITF_CACHE_DIR`), they are replayed directly with zero
//!   external process calls.
//! - Otherwise, a local `quint` binary is preferred over `npx`.
//! - If neither pre-cached traces nor a runnable Quint binary is available, the
//!   tests skip cleanly unless `OD_REQUIRE_QUINT=1` is set.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use od_device::storage::{
    BootRecovery, FailedSectors, NorFlashRegion, PersistentConfigStore, StorageError,
    BOOT_LOOP_DEFAULTS_THRESHOLD, MAX_PERSISTED_CONFIG_LEN, SECTOR_SIZE, SLOT_HEADER_LEN,
    STORE_SECTORS,
};
use od_proto::config::encode_config;
use od_proto::generated::tlv_schema::SystemConfig;
use serde_json::Value;
use sha2::{Digest, Sha256};

const QUINT_PKG: &str = "@informalsystems/quint@0.35.0";
const SEED: u64 = 42;
const MAX_STEPS: usize = 45;
const EXPECTED_TRACE_COUNT: usize = 250;
const SECTOR_BOOT_LOG: u32 = 2;

const OBSERVATIONS: [&str; 7] = [
    "CommitCrashRecovery",
    "BootLoopRollback",
    "RollbackConfirmedClean",
    "DoubleFallbackToDefaults",
    "CommittedNewConfigFencing",
    "UnhealthyCommitBusy",
    "HealthyReclaimAndAdvance",
];

// ---- ITF JSON parsing ----

#[derive(Clone, Debug, PartialEq, Eq)]
struct ModelSlot {
    status: String,
    gen: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ModelState {
    index: usize,
    slot_a: ModelSlot,
    slot_b: ModelSlot,
    boot_streak: u16,
    booted: bool,
    active_slot: i64,
    active_gen: u32,
    boot_healthy: bool,
    failed_sectors: BTreeSet<u32>,
    committed_this_boot: bool,
    last_recovery: String,
    last_observed_streak: u16,
    rollback_slot: i64,
    rollback_gen: u32,
    crash_violation: bool,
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

fn parse_set(v: &Value) -> &[Value] {
    v.get("#set")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .expect("expected #set array")
}

fn parse_slot(v: &Value) -> ModelSlot {
    ModelSlot {
        status: v["status"].as_str().expect("slot status").to_owned(),
        gen: u32::try_from(parse_bigint(&v["gen"])).expect("slot gen"),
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
            let failed_sectors = parse_set(&s["failedSectors"])
                .iter()
                .map(|x| u32::try_from(parse_bigint(x)).expect("sector id"))
                .collect();
            ModelState {
                index: st["#meta"]["index"]
                    .as_u64()
                    .map(|n| n as usize)
                    .unwrap_or(idx),
                slot_a: parse_slot(&s["slotA"]),
                slot_b: parse_slot(&s["slotB"]),
                boot_streak: u16::try_from(parse_bigint(&s["bootStreak"])).expect("bootStreak"),
                booted: s["booted"].as_bool().expect("booted"),
                active_slot: parse_bigint(&s["activeSlot"]),
                active_gen: u32::try_from(parse_bigint(&s["activeGen"])).expect("activeGen"),
                boot_healthy: s["bootHealthy"].as_bool().expect("bootHealthy"),
                failed_sectors,
                committed_this_boot: s["committedThisBoot"].as_bool().expect("committedThisBoot"),
                last_recovery: s["lastRecovery"].as_str().expect("lastRecovery").to_owned(),
                last_observed_streak: u16::try_from(parse_bigint(&s["lastObservedStreak"]))
                    .expect("lastObservedStreak"),
                rollback_slot: parse_bigint(&s["rollbackSlot"]),
                rollback_gen: u32::try_from(parse_bigint(&s["rollbackGen"])).expect("rollbackGen"),
                crash_violation: s["crashViolation"].as_bool().expect("crashViolation"),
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
    let bytes = fs::read(root.join("specs/config_store.qnt"))
        .unwrap_or_else(|e| panic!("read specs/config_store.qnt: {e}"));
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
        let base_dir = std::env::var_os("OD_CONFIG_STORE_ITF_CACHE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| root.join("target/config-store-itf"));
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

        let spec = root.join("specs/config_store.qnt");

        for witness in OBSERVATIONS {
            let out_file = witnesses_dir.join(format!("{witness}.itf.json"));
            let output = runner
                .command(&root)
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
                &format!("--max-steps={MAX_STEPS}"),
                &format!("--max-samples={EXPECTED_TRACE_COUNT}"),
                &format!("--n-traces={EXPECTED_TRACE_COUNT}"),
                &format!("--out-itf={}", pattern.to_str().expect("utf8 pattern")),
            ])
            .output()
            .expect("invoke quint for simulation traces");
        assert!(
            output.status.success(),
            "quint trace generation failed: {}",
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
                "note: skipping config_store Quint ITF replay ({reason}); install `quint`, pre-populate target/config-store-itf, or set OD_CONFIG_STORE_ITF_CACHE_DIR (set OD_REQUIRE_QUINT=1 to fail hard)"
            );
            None
        }
    }
}

// ---- Simulated 3-sector NOR flash with crash / torn-write injection ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FlashFault {
    None,
    /// Power fails mid-erase of `sector`, leaving torn/unreadable bytes in that sector.
    EraseTorn(u32),
    /// Power fails mid-payload write to `sector`, programming only a prefix of the payload.
    PayloadWriteTorn(u32),
    /// Power fails mid-header write to `sector`, programming only the first 8 header bytes.
    HeaderWriteTorn(u32),
    /// Power fails right before programming the boot-log healthy word (`0x00`).
    BootLogWrite,
}

struct CrashableNorFlash {
    data: [u8; (STORE_SECTORS as usize) * SECTOR_SIZE],
    word_writes: [u8; (STORE_SECTORS as usize) * SECTOR_SIZE / 4],
    max_word_writes: u8,
    fault: FlashFault,
}

impl CrashableNorFlash {
    fn new() -> Self {
        Self {
            data: [0xFF; (STORE_SECTORS as usize) * SECTOR_SIZE],
            word_writes: [0; (STORE_SECTORS as usize) * SECTOR_SIZE / 4],
            max_word_writes: 0,
            fault: FlashFault::None,
        }
    }

    fn sector_slice(&self, sector: u32) -> &[u8] {
        let start = (sector as usize) * SECTOR_SIZE;
        &self.data[start..start + SECTOR_SIZE]
    }
}

impl NorFlashRegion for CrashableNorFlash {
    type Error = &'static str;

    fn read(&mut self, offset: u32, buf: &mut [u8]) -> Result<(), Self::Error> {
        let start = offset as usize;
        let end = start + buf.len();
        buf.copy_from_slice(&self.data[start..end]);
        Ok(())
    }

    fn write(&mut self, offset: u32, data: &[u8]) -> Result<(), Self::Error> {
        let start = offset as usize;
        let sector = offset / (SECTOR_SIZE as u32);
        let in_sector = offset % (SECTOR_SIZE as u32);

        match self.fault {
            FlashFault::PayloadWriteTorn(target)
                if sector == target && in_sector == SLOT_HEADER_LEN as u32 =>
            {
                let partial = (data.len() / 2).max(1).min(data.len());
                for (dst, &src) in self.data[start..start + partial]
                    .iter_mut()
                    .zip(&data[..partial])
                {
                    *dst &= src;
                }
                return Err("injected power loss during payload write");
            }
            FlashFault::HeaderWriteTorn(target) if sector == target && in_sector == 0 => {
                // Program only the first half of the 16-byte header, leaving length/CRCs torn.
                let partial = (SLOT_HEADER_LEN / 2).min(data.len());
                for (dst, &src) in self.data[start..start + partial]
                    .iter_mut()
                    .zip(&data[..partial])
                {
                    *dst &= src;
                }
                return Err("injected power loss during header write");
            }
            FlashFault::BootLogWrite if sector == SECTOR_BOOT_LOG => {
                return Err("injected power loss before boot-log write");
            }
            _ => {}
        }

        if !data.is_empty() {
            for word in (start / 4)..=((start + data.len() - 1) / 4) {
                self.word_writes[word] = self.word_writes[word].saturating_add(1);
                self.max_word_writes = self.max_word_writes.max(self.word_writes[word]);
            }
            for (dst, &src) in self.data[start..start + data.len()].iter_mut().zip(data) {
                *dst &= src;
            }
        }
        Ok(())
    }

    fn erase_sector(&mut self, sector_index: u32) -> Result<(), Self::Error> {
        let start = (sector_index as usize) * SECTOR_SIZE;
        if self.fault == FlashFault::EraseTorn(sector_index) {
            // Simulate an interrupted NOR erase: magic & header bytes partially erased/corrupted.
            self.data[start..start + SLOT_HEADER_LEN].fill(0xFF);
            self.data[start + SLOT_HEADER_LEN] = 0xA5;
            self.word_writes[start / 4..(start + SECTOR_SIZE) / 4].fill(0);
            return Err("injected power loss during sector erase");
        }
        self.data[start..start + SECTOR_SIZE].fill(0xFF);
        self.word_writes[start / 4..(start + SECTOR_SIZE) / 4].fill(0);
        Ok(())
    }
}

// ---- Deterministic valid FlexTLV config blobs per generation ----

fn make_config_blob(ic_type: u16) -> Vec<u8> {
    let mut pkts = [0u8; 128];
    let mut sys = SystemConfig::zeroed();
    sys.set_ic_type(ic_type);
    pkts[0] = 0;
    pkts[1] = SystemConfig::<()>::ID;
    pkts[2..2 + SystemConfig::<()>::HEAD_LEN].copy_from_slice(sys.as_bytes());
    let pos = 2 + SystemConfig::<()>::HEAD_LEN;
    let mut out = [0u8; 256];
    let len = encode_config(&pkts[..pos], &mut out).expect("encode valid FlexTLV config");
    out[..len].to_vec()
}

fn config_for_gen(gen: u32) -> Vec<u8> {
    // Distinct valid FlexTLV config per generation: 0 = default, 1..=3 = committed generations.
    make_config_blob(10 + gen as u16)
}

fn map_recovery(s: &str) -> BootRecovery {
    match s {
        "none" => BootRecovery::None,
        "default_initial" => BootRecovery::DefaultInitial,
        "rolled_back" => BootRecovery::RolledBackToPrevious,
        "defaults_fallback" => BootRecovery::FellBackToDefaults,
        other => panic!("unexpected model recovery string: {other:?}"),
    }
}

fn expected_failed_sectors(set: &BTreeSet<u32>) -> FailedSectors {
    match (set.contains(&0), set.contains(&1)) {
        (false, false) => FailedSectors::NONE,
        (true, false) => FailedSectors::SLOT_A,
        (false, true) => FailedSectors::SLOT_B,
        (true, true) => FailedSectors::BOTH,
    }
}

fn expected_active_slot(slot: i64) -> Option<u32> {
    match slot {
        -1 => None,
        0 => Some(0),
        1 => Some(1),
        other => panic!("unexpected model activeSlot: {other}"),
    }
}

// ---- Replay engine ----

fn replay_trace(trace_name: &str, states: &[ModelState]) -> Result<(), String> {
    assert!(!states.is_empty(), "{trace_name}: empty trace");
    let ctx_err = |step: usize, event: &str, msg: String| -> String {
        format!("seed={SEED} trace={trace_name} step={step} event={event:?}: {msg}")
    };

    let default_cfg = config_for_gen(0);
    let mut flash = CrashableNorFlash::new();
    let mut store = PersistentConfigStore::new();
    let mut committed_new_config = false;
    let mut buf = [0u8; MAX_PERSISTED_CONFIG_LEN];

    for i in 1..states.len() {
        let prev = &states[i - 1];
        let curr = &states[i];

        // Stuttering step (`s' = s`).
        if curr.event == prev.event
            && curr.slot_a == prev.slot_a
            && curr.slot_b == prev.slot_b
            && curr.boot_streak == prev.boot_streak
            && curr.booted == prev.booted
            && curr.active_slot == prev.active_slot
            && curr.active_gen == prev.active_gen
            && curr.boot_healthy == prev.boot_healthy
            && curr.failed_sectors == prev.failed_sectors
            && curr.committed_this_boot == prev.committed_this_boot
            && curr.last_recovery == prev.last_recovery
            && curr.last_observed_streak == prev.last_observed_streak
        {
            continue;
        }

        let step = curr.index;
        let ev = curr.event.as_str();
        if curr.crash_violation {
            return Err(ctx_err(step, ev, "model crashViolation became true".into()));
        }

        match ev {
            "boot_and_load" => {
                let outcome = store
                    .boot_and_load(&mut flash, &default_cfg, &mut buf)
                    .map_err(|e| ctx_err(step, ev, format!("boot_and_load failed: {e:?}")))?;
                committed_new_config = false;

                let observed_capped = outcome.unconfirmed_boots.min(BOOT_LOOP_DEFAULTS_THRESHOLD);
                if observed_capped != curr.last_observed_streak {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!(
                            "unconfirmed_boots mismatch: rust={} (capped {}) vs model={}",
                            outcome.unconfirmed_boots, observed_capped, curr.last_observed_streak
                        ),
                    ));
                }
                let want_rec = map_recovery(&curr.last_recovery);
                if outcome.recovery != want_rec || store.last_recovery() != want_rec {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!(
                            "recovery mismatch: rust={:?} vs model={:?}",
                            outcome.recovery, want_rec
                        ),
                    ));
                }
                if outcome.generation != curr.active_gen {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!(
                            "generation mismatch: rust={} vs model={}",
                            outcome.generation, curr.active_gen
                        ),
                    ));
                }
                if store.active_slot() != expected_active_slot(curr.active_slot) {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!(
                            "active_slot mismatch: rust={:?} vs model={}",
                            store.active_slot(),
                            curr.active_slot
                        ),
                    ));
                }
                if store.failed_sectors() != expected_failed_sectors(&curr.failed_sectors) {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!(
                            "failed_sectors mismatch: rust={:?} vs model={:?}",
                            store.failed_sectors(),
                            curr.failed_sectors
                        ),
                    ));
                }
                if store.is_boot_healthy() != curr.boot_healthy {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!(
                            "is_boot_healthy mismatch: rust={} vs model={}",
                            store.is_boot_healthy(),
                            curr.boot_healthy
                        ),
                    ));
                }
                let expected_blob = config_for_gen(curr.active_gen);
                if &buf[..outcome.len] != expected_blob.as_slice() {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!("loaded config payload mismatch for gen {}", curr.active_gen),
                    ));
                }
            }
            "mark_boot_healthy" => {
                store
                    .mark_boot_healthy(&mut flash)
                    .map_err(|e| ctx_err(step, ev, format!("mark_boot_healthy failed: {e:?}")))?;
                if !store.is_boot_healthy() || store.failed_sectors() != FailedSectors::NONE {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!(
                            "expected healthy with no failed_sectors, got healthy={} failed={:?}",
                            store.is_boot_healthy(),
                            store.failed_sectors()
                        ),
                    ));
                }
            }
            "healthy_crash_erase" => {
                // Identify which failed sector was torn in the model transition.
                let bad_sector = if curr.slot_a.status == "torn" && prev.slot_a.status != "torn" {
                    0
                } else if curr.slot_b.status == "torn" && prev.slot_b.status != "torn" {
                    1
                } else if prev.failed_sectors.contains(&0) && curr.slot_a.status == "torn" {
                    0
                } else if prev.failed_sectors.contains(&1) && curr.slot_b.status == "torn" {
                    1
                } else {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!(
                            "could not determine torn failed sector: prev={prev:?} curr={curr:?}"
                        ),
                    ));
                };
                flash.fault = FlashFault::EraseTorn(bad_sector);
                let res = store.mark_boot_healthy(&mut flash);
                flash.fault = FlashFault::None;
                if !matches!(res, Err(StorageError::Flash(_))) {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!("expected Flash error on healthy_crash_erase({bad_sector}), got {res:?}"),
                    ));
                }
                // Power lost: wipe volatile RAM state.
                store = PersistentConfigStore::new();
                committed_new_config = false;
            }
            "healthy_crash_log" => {
                flash.fault = FlashFault::BootLogWrite;
                let res = store.mark_boot_healthy(&mut flash);
                flash.fault = FlashFault::None;
                if !matches!(res, Err(StorageError::Flash(_))) {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!("expected Flash error on healthy_crash_log, got {res:?}"),
                    ));
                }
                // Power lost: wipe volatile RAM state.
                store = PersistentConfigStore::new();
                committed_new_config = false;
            }
            "commit_ok" => {
                if !store.can_commit() {
                    return Err(ctx_err(
                        step,
                        ev,
                        "expected store.can_commit() == true before commit_ok".into(),
                    ));
                }
                let blob = config_for_gen(curr.active_gen);
                let committed_gen = store
                    .commit(&mut flash, &blob)
                    .map_err(|e| ctx_err(step, ev, format!("commit failed: {e:?}")))?;
                committed_new_config = true;
                if committed_gen != curr.active_gen {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!(
                            "committed gen mismatch: rust={committed_gen} vs model={}",
                            curr.active_gen
                        ),
                    ));
                }
                if store.active_slot() != expected_active_slot(curr.active_slot) {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!(
                            "post-commit active_slot mismatch: rust={:?} vs model={}",
                            store.active_slot(),
                            curr.active_slot
                        ),
                    ));
                }
                if store.can_commit() {
                    return Err(ctx_err(
                        step,
                        ev,
                        "store.can_commit() must be false immediately after commit_ok".into(),
                    ));
                }
            }
            "commit_busy" => {
                if store.can_commit() {
                    return Err(ctx_err(
                        step,
                        ev,
                        "expected store.can_commit() == false before commit_busy".into(),
                    ));
                }
                let flash_before = flash.data;
                let blob = config_for_gen(1);
                let res = store.commit(&mut flash, &blob);
                if res != Err(StorageError::Busy) {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!("expected StorageError::Busy, got {res:?}"),
                    ));
                }
                if flash.data != flash_before {
                    return Err(ctx_err(step, ev, "commit_busy mutated flash bytes".into()));
                }
            }
            "commit_crash_erase" | "commit_crash_payload" | "commit_crash_header" => {
                if !store.can_commit() {
                    return Err(ctx_err(
                        step,
                        ev,
                        "expected store.can_commit() == true before commit crash".into(),
                    ));
                }
                let target = store.inactive_sector();
                let active_snapshot = store
                    .active_slot()
                    .map(|slot| (slot, flash.sector_slice(slot).to_vec()));
                flash.fault = match ev {
                    "commit_crash_erase" => FlashFault::EraseTorn(target),
                    "commit_crash_payload" => FlashFault::PayloadWriteTorn(target),
                    "commit_crash_header" => FlashFault::HeaderWriteTorn(target),
                    _ => unreachable!(),
                };
                let blob = config_for_gen(prev.active_gen + 1);
                let res = store.commit(&mut flash, &blob);
                flash.fault = FlashFault::None;
                if !matches!(res, Err(StorageError::Flash(_))) {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!("expected Flash error during {ev}, got {res:?}"),
                    ));
                }
                if let Some((slot, snap)) = active_snapshot {
                    if flash.sector_slice(slot) != snap.as_slice() {
                        return Err(ctx_err(
                            step,
                            ev,
                            format!("active slot {slot} was mutated during {ev}"),
                        ));
                    }
                }
                // Power lost: wipe volatile RAM state.
                store = PersistentConfigStore::new();
                committed_new_config = false;
            }
            "reclaim_ok" => {
                if !store.is_boot_healthy() || committed_new_config {
                    return Err(ctx_err(
                        step,
                        ev,
                        format!(
                            "reclaim_ok allowed only when healthy && !committed_new_config (healthy={}, committed={})",
                            store.is_boot_healthy(),
                            committed_new_config
                        ),
                    ));
                }
                let target = store.inactive_sector();
                flash
                    .erase_sector(target)
                    .map_err(|e| ctx_err(step, ev, format!("reclaim erase failed: {e:?}")))?;
            }
            "reclaim_crash" => {
                if !store.is_boot_healthy() || committed_new_config {
                    return Err(ctx_err(
                        step,
                        ev,
                        "reclaim_crash requires healthy && !committed_new_config".into(),
                    ));
                }
                let target = store.inactive_sector();
                let active_snapshot = store
                    .active_slot()
                    .map(|slot| (slot, flash.sector_slice(slot).to_vec()));
                flash.fault = FlashFault::EraseTorn(target);
                let res = flash.erase_sector(target);
                flash.fault = FlashFault::None;
                if res.is_ok() {
                    return Err(ctx_err(
                        step,
                        ev,
                        "expected erase error during reclaim_crash".into(),
                    ));
                }
                if let Some((slot, snap)) = active_snapshot {
                    if flash.sector_slice(slot) != snap.as_slice() {
                        return Err(ctx_err(
                            step,
                            ev,
                            format!("active slot {slot} was mutated during reclaim_crash"),
                        ));
                    }
                }
                // Power lost: wipe volatile RAM state.
                store = PersistentConfigStore::new();
                committed_new_config = false;
            }
            "reclaim_blocked" => {
                if store.is_boot_healthy() && !committed_new_config {
                    return Err(ctx_err(
                        step,
                        ev,
                        "reclaim_blocked fired while store was healthy and !committed_new_config"
                            .into(),
                    ));
                }
                // Verify protected rollback slot (if any) is still intact in flash.
                if curr.rollback_slot >= 0 {
                    let rb_slot = curr.rollback_slot as u32;
                    let header_magic = &flash.sector_slice(rb_slot)[..4];
                    if header_magic != b"ODCF" {
                        return Err(ctx_err(
                            step,
                            ev,
                            format!(
                                "protected rollback slot {rb_slot} (gen {}) lost ODCF magic",
                                curr.rollback_gen
                            ),
                        ));
                    }
                }
            }
            "reboot" => {
                store = PersistentConfigStore::new();
                committed_new_config = false;
            }
            other => {
                return Err(ctx_err(
                    step,
                    ev,
                    format!("unhandled model event {other:?}"),
                ));
            }
        }

        // Verify nRF52 NVMC 2-write-per-word (nWRITE <= 2) compliance at every step.
        if flash.max_word_writes > 2 {
            return Err(ctx_err(
                step,
                ev,
                format!(
                    "NOR word write limit exceeded: max_word_writes={} > 2",
                    flash.max_word_writes
                ),
            ));
        }
    }

    Ok(())
}

#[test]
fn replay_config_store_named_witnesses() {
    let Some((witnesses_dir, _)) = ensure_quint_fixtures() else {
        return;
    };

    for witness in OBSERVATIONS {
        let path = witnesses_dir.join(format!("{witness}.itf.json"));
        let states = parse_itf_trace(&path);
        replay_trace(witness, &states)
            .unwrap_or_else(|err| panic!("witness {witness} failed replay:\n{err}"));
    }
}

#[test]
fn replay_config_store_seeded_simulation_traces() {
    let Some((_, traces_dir)) = ensure_quint_fixtures() else {
        return;
    };

    let mut replayed = 0usize;
    for i in 0..EXPECTED_TRACE_COUNT {
        let name = format!("trace_{i}");
        let path = traces_dir.join(format!("{name}.itf.json"));
        let states = parse_itf_trace(&path);
        replay_trace(&name, &states)
            .unwrap_or_else(|err| panic!("simulation trace {name} failed replay:\n{err}"));
        replayed += 1;
    }
    assert_eq!(replayed, EXPECTED_TRACE_COUNT);
}
