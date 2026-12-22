use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader},
    path::Path,
    process::{Command, Stdio},
    sync::Mutex,
    time::Instant,
};

/// All workspace crates carrying Kani proof harnesses (`OD-176`).
pub const VERIFIED_CRATES: &[&str] = &[
    "od-proto",
    "od-crypto-rust",
    "od-device",
    "od-device-net",
    "od-device-ble",
    "od-ota",
    "od-imaging",
    "od-host",
    "od-bridge",
];

/// Fast subset for rapid local iteration (excludes `od-proto`'s large suite).
pub const FAST_CRATES: &[&str] = &[
    "od-crypto-rust",
    "od-device",
    "od-device-net",
    "od-device-ble",
    "od-ota",
    "od-imaging",
    "od-host",
    "od-bridge",
];

/// Per-harness verification budget in seconds (measured at `-j4` per `AGENTS.md`).
pub const PER_HARNESS_BUDGET_SECS: f64 = 30.0;

/// Total workspace verification budget in seconds, excluding initial compile (`AGENTS.md`).
pub const TOTAL_VERIFY_BUDGET_SECS: f64 = 180.0;

/// The 4 documented `od-proto::pipe_receiver::kani_proofs` modulo exceptions (`AGENTS.md`).
pub const DOCUMENTED_HARNESS_EXCEPTIONS: &[(&str, &str)] = &[
    (
        "od-proto",
        "pipe_receiver::kani_proofs::proof_pipe_receiver_sr_hole_fill_drains_k2_empty_tail",
    ),
    (
        "od-proto",
        "pipe_receiver::kani_proofs::proof_pipe_receiver_sr_hole_fill_drains_k2_preserved_tail",
    ),
    (
        "od-proto",
        "pipe_receiver::kani_proofs::proof_pipe_receiver_sr_ooo_buffer_and_dup_preservation",
    ),
    (
        "od-proto",
        "pipe_receiver::kani_proofs::proof_pipe_receiver_sr_hole_fill_drains_k1",
    ),
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KaniArgs {
    pub crates: Vec<String>,
    pub jobs: usize,
    pub jobs_explicit: bool,
    pub check_budgets: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct HarnessTiming {
    pub harness: String,
    pub verify_secs: f64,
    pub failed: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CrateReport {
    pub crate_name: String,
    pub passed: usize,
    pub failed: usize,
    pub total: usize,
    pub wall_verify_secs: f64,
    pub harnesses: Vec<HarnessTiming>,
}

impl CrateReport {
    pub fn max_harness_secs(&self) -> f64 {
        self.harnesses
            .iter()
            .map(|h| h.verify_secs)
            .fold(0.0_f64, f64::max)
    }
}

pub fn parse_args(args: impl Iterator<Item = String>) -> Result<KaniArgs, String> {
    let mut all = false;
    let mut fast = false;
    let mut explicit_crates: Vec<String> = Vec::new();
    let mut jobs: usize = 10;
    let mut jobs_explicit = false;
    let mut check_budgets = false;

    let mut iter = args.peekable();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--all" => all = true,
            "--fast" => fast = true,
            "--check-budgets" => check_budgets = true,
            "--crate" | "-p" => {
                let name = iter
                    .next()
                    .ok_or_else(|| "missing crate name after --crate".to_owned())?;
                if !VERIFIED_CRATES.contains(&name.as_str()) {
                    return Err(format!(
                        "unknown Kani crate {:?} (expected one of: {})",
                        name,
                        VERIFIED_CRATES.join(", ")
                    ));
                }
                if !explicit_crates.contains(&name) {
                    explicit_crates.push(name);
                }
            }
            "-j" | "--jobs" => {
                let raw = iter
                    .next()
                    .ok_or_else(|| format!("missing job count after {arg}"))?;
                let parsed: usize = raw.parse().map_err(|_| {
                    format!("invalid job count {:?} (expected positive integer)", raw)
                })?;
                if parsed == 0 {
                    return Err("job count must be >= 1".to_owned());
                }
                jobs = parsed;
                jobs_explicit = true;
            }
            other if other.starts_with("-j") && other.len() > 2 => {
                let raw = &other[2..];
                let parsed: usize = raw.parse().map_err(|_| {
                    format!("invalid job count {:?} (expected positive integer)", raw)
                })?;
                if parsed == 0 {
                    return Err("job count must be >= 1".to_owned());
                }
                jobs = parsed;
                jobs_explicit = true;
            }
            other => {
                return Err(format!(
                    "unknown argument {:?}\nUsage: cargo xtask kani [--all | --fast] [--crate <name>]... [-j <N>] [--check-budgets]",
                    other
                ));
            }
        }
    }

    if all && fast {
        return Err("cannot combine --all and --fast".to_owned());
    }
    if !explicit_crates.is_empty() && (all || fast) {
        return Err("cannot combine --crate with --all or --fast".to_owned());
    }

    let crates = if !explicit_crates.is_empty() {
        explicit_crates
    } else if fast {
        FAST_CRATES.iter().map(|s| (*s).to_owned()).collect()
    } else {
        VERIFIED_CRATES.iter().map(|s| (*s).to_owned()).collect()
    };

    Ok(KaniArgs {
        crates,
        jobs,
        jobs_explicit,
        check_budgets,
    })
}

pub fn is_documented_exception(crate_name: &str, harness: &str) -> bool {
    DOCUMENTED_HARNESS_EXCEPTIONS
        .iter()
        .any(|&(c, h)| c == crate_name && (harness == h || harness.ends_with(&format!("::{h}"))))
}

#[derive(Default)]
struct TerseParser {
    thread_harnesses: BTreeMap<usize, String>,
    active_thread: Option<usize>,
    single_harness: Option<String>,
    pending_failed: bool,
    harnesses: Vec<HarnessTiming>,
    summary: Option<(usize, usize, usize)>,
}

impl TerseParser {
    fn feed_line(&mut self, line: &str) {
        let trimmed = line.trim();
        if let Some((tid, rest)) = parse_thread_prefix(trimmed) {
            self.active_thread = Some(tid);
            if let Some(name) = parse_checking_harness(rest) {
                self.thread_harnesses.insert(tid, name.to_owned());
                self.pending_failed = false;
                return;
            }
            self.feed_body(rest);
            return;
        }

        if let Some(name) = parse_checking_harness(trimmed) {
            self.active_thread = None;
            self.single_harness = Some(name.to_owned());
            self.pending_failed = false;
            return;
        }

        self.feed_body(trimmed);
    }

    fn feed_body(&mut self, body: &str) {
        if body.contains("VERIFICATION:- FAILED") {
            self.pending_failed = true;
        } else if body.contains("VERIFICATION:- SUCCESSFUL") {
            self.pending_failed = false;
        } else if let Some(secs) = parse_verification_time(body) {
            let harness = match self.active_thread {
                Some(tid) => self
                    .thread_harnesses
                    .remove(&tid)
                    .unwrap_or_else(|| format!("thread-{tid}")),
                None => self
                    .single_harness
                    .take()
                    .unwrap_or_else(|| "unknown".to_owned()),
            };
            self.harnesses.push(HarnessTiming {
                harness,
                verify_secs: secs,
                failed: self.pending_failed,
            });
            self.pending_failed = false;
        } else if let Some(summary) = parse_summary_line(body) {
            self.summary = Some(summary);
        }
    }

    fn finish(self, crate_name: &str, wall_verify_secs: f64) -> CrateReport {
        let (passed, failed, total) = match self.summary {
            Some(s) => s,
            None => {
                let failed = self.harnesses.iter().filter(|h| h.failed).count();
                let total = self.harnesses.len();
                (total - failed, failed, total)
            }
        };
        CrateReport {
            crate_name: crate_name.to_owned(),
            passed,
            failed,
            total,
            wall_verify_secs,
            harnesses: self.harnesses,
        }
    }
}

fn parse_thread_prefix(line: &str) -> Option<(usize, &str)> {
    let rest = line.strip_prefix("Thread ")?;
    let (digits, after) = rest.split_once(':')?;
    let tid = digits.trim().parse::<usize>().ok()?;
    Some((tid, after.trim()))
}

fn parse_checking_harness(text: &str) -> Option<&str> {
    let rest = text.strip_prefix("Checking harness ")?;
    Some(rest.strip_suffix("...").unwrap_or(rest).trim())
}

fn parse_verification_time(text: &str) -> Option<f64> {
    let rest = text.strip_prefix("Verification Time:")?.trim();
    let num = rest.strip_suffix('s')?.trim();
    num.parse::<f64>().ok()
}

fn parse_summary_line(text: &str) -> Option<(usize, usize, usize)> {
    // e.g. "Complete - 2 successfully verified harnesses, 0 failures, 2 total."
    let rest = text.strip_prefix("Complete - ")?;
    let mut parts = rest.split(',');
    let passed = parts
        .next()?
        .split_whitespace()
        .next()?
        .parse::<usize>()
        .ok()?;
    let failed = parts
        .next()?
        .split_whitespace()
        .next()?
        .parse::<usize>()
        .ok()?;
    let total = parts
        .next()?
        .split_whitespace()
        .next()?
        .parse::<usize>()
        .ok()?;
    Some((passed, failed, total))
}

pub fn check_budgets(reports: &[CrateReport], total_verify_secs: f64) -> Result<(), Vec<String>> {
    let mut violations = Vec::new();
    for report in reports {
        if report.failed > 0 {
            violations.push(format!(
                "{}: {} harness(es) failed",
                report.crate_name, report.failed
            ));
        }
        if report.total == 0 {
            violations.push(format!("{}: 0 Kani harnesses found", report.crate_name));
        }
        for h in &report.harnesses {
            if h.verify_secs > PER_HARNESS_BUDGET_SECS
                && !is_documented_exception(&report.crate_name, &h.harness)
            {
                violations.push(format!(
                    "{}::{}: {:.2}s exceeds {:.0}s per-harness budget",
                    report.crate_name, h.harness, h.verify_secs, PER_HARNESS_BUDGET_SECS
                ));
            }
        }
    }
    if total_verify_secs > TOTAL_VERIFY_BUDGET_SECS {
        violations.push(format!(
            "total verify time {:.2}s exceeds {:.0}s workspace budget",
            total_verify_secs, TOTAL_VERIFY_BUDGET_SECS
        ));
    }
    if violations.is_empty() {
        Ok(())
    } else {
        Err(violations)
    }
}

fn build_kani_command(
    root: &Path,
    crate_name: &str,
    jobs: usize,
    harness: Option<&str>,
) -> Command {
    // `od-bridge` depends on `flutter_rust_bridge` -> `backtrace`, which currently fails to
    // compile under Kani's nightly toolchain (`E0659: unreachable is ambiguous`). As documented
    // in `crates/od-bridge/src/cache_policy.rs`, its `core`-only policy kernel is verified
    // directly with standalone `kani --tests`.
    let mut c = if crate_name == "od-bridge" {
        let mut cmd = Command::new("kani");
        cmd.current_dir(root)
            .args(["--tests", "crates/od-bridge/src/cache_policy.rs"]);
        cmd
    } else {
        let mut cmd = Command::new("cargo");
        cmd.current_dir(root).args(["kani", "-p", crate_name]);
        // `od-ota`'s MCUmgr SMP proofs are gated behind the default-OFF `ota-smp` feature.
        if crate_name == "od-ota" {
            cmd.arg("--all-features");
        }
        cmd
    };
    if let Some(h) = harness {
        c.args(["--harness", h]);
    }
    c.args(["--output-format", "terse", "-j", &jobs.to_string()]);
    c
}

fn run_crate(
    root: &Path,
    crate_name: &str,
    jobs: usize,
    first_verify_start: &Mutex<Option<Instant>>,
) -> Result<CrateReport, String> {
    println!("=== kani: {crate_name} (-j {jobs}) ===");
    let spawn_time = Instant::now();
    let mut child = build_kani_command(root, crate_name, jobs, None)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|err| format!("failed to spawn kani for `{crate_name}`: {err}"))?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| format!("failed to capture stdout for `cargo kani -p {crate_name}`"))?;
    let reader = BufReader::new(stdout);
    let mut parser = TerseParser::default();
    let mut verify_start: Option<Instant> = None;

    for line_res in reader.lines() {
        let line = line_res.map_err(|err| format!("reading kani stdout: {err}"))?;
        if verify_start.is_none() && line.contains("Checking harness ") {
            let now = Instant::now();
            verify_start = Some(now);
            if let Ok(mut guard) = first_verify_start.lock() {
                guard.get_or_insert(now);
            }
        }
        parser.feed_line(&line);
    }

    let status = child
        .wait()
        .map_err(|err| format!("waiting for `cargo kani -p {crate_name}`: {err}"))?;
    let wall_verify_secs = verify_start
        .map(|start| start.elapsed())
        .unwrap_or_else(|| spawn_time.elapsed())
        .as_secs_f64();

    let report = parser.finish(crate_name, wall_verify_secs);
    println!(
        "  -> {}: {}/{} passed, {} failed, max harness {:.2}s, verify wall {:.2}s",
        report.crate_name,
        report.passed,
        report.total,
        report.failed,
        report.max_harness_secs(),
        report.wall_verify_secs
    );
    for h in &report.harnesses {
        if h.failed {
            eprintln!(
                "  FAIL: {}::{} ({:.2}s)",
                report.crate_name, h.harness, h.verify_secs
            );
        } else if h.verify_secs > PER_HARNESS_BUDGET_SECS {
            let tag = if is_documented_exception(&report.crate_name, &h.harness) {
                "documented exception"
            } else {
                "OVER 30s BUDGET"
            };
            println!(
                "  SLOW ({tag}): {}::{} ({:.2}s)",
                report.crate_name, h.harness, h.verify_secs
            );
        }
    }

    if !status.success() {
        return Err(format!(
            "cargo kani -p {crate_name} failed with status {status} ({} failures)",
            report.failed
        ));
    }
    if report.failed > 0 {
        return Err(format!(
            "cargo kani -p {crate_name} reported {} failed harness(es)",
            report.failed
        ));
    }
    if report.total == 0 {
        return Err(format!(
            "cargo kani -p {crate_name} executed 0 harnesses (expected verified proofs)"
        ));
    }
    Ok(report)
}

/// Re-verify a single non-exempt harness at `-j4` when high parallelism (`-j10`) pushed it
/// slightly above the 30s per-harness limit (`AGENTS.md` defines the 30s budget at `-j4`).
fn recheck_harness_at_j4(root: &Path, crate_name: &str, harness: &str) -> Result<f64, String> {
    println!("  rechecking {crate_name}::{harness} at -j4 (per AGENTS.md 30s budget)...");
    let output = build_kani_command(root, crate_name, 4, Some(harness))
        .output()
        .map_err(|err| format!("failed to recheck {crate_name}::{harness} at -j4: {err}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut parser = TerseParser::default();
    for line in stdout.lines() {
        parser.feed_line(line);
    }
    let report = parser.finish(crate_name, 0.0);
    if !output.status.success() || report.failed > 0 {
        return Err(format!("{crate_name}::{harness} failed during -j4 recheck"));
    }
    let secs = report
        .harnesses
        .first()
        .map(|h| h.verify_secs)
        .ok_or_else(|| format!("missing timing in -j4 recheck for {crate_name}::{harness}"))?;
    println!("    -> {crate_name}::{harness} at -j4: {secs:.2}s");
    Ok(secs)
}

fn print_summary_table(reports: &[CrateReport], total_wall_verify_secs: f64) {
    let total_passed: usize = reports.iter().map(|r| r.passed).sum();
    let total_failed: usize = reports.iter().map(|r| r.failed).sum();
    let total_harnesses: usize = reports.iter().map(|r| r.total).sum();
    let overall_max: f64 = reports
        .iter()
        .map(CrateReport::max_harness_secs)
        .fold(0.0_f64, f64::max);

    println!("\n=== Kani Workspace Summary ===");
    println!(
        "{:<16} | {:>6} | {:>6} | {:>6} | {:>11} | {:>10}",
        "Crate", "Passed", "Failed", "Total", "Max Harness", "Verify (s)"
    );
    println!(
        "{:-<16}-+-{:-<6}-+-{:-<6}-+-{:-<6}-+-{:-<11}-+-{:-<10}",
        "", "", "", "", "", ""
    );
    for r in reports {
        println!(
            "{:<16} | {:>6} | {:>6} | {:>6} | {:>9.2} s | {:>8.2} s",
            r.crate_name,
            r.passed,
            r.failed,
            r.total,
            r.max_harness_secs(),
            r.wall_verify_secs
        );
    }
    println!(
        "{:-<16}-+-{:-<6}-+-{:-<6}-+-{:-<6}-+-{:-<11}-+-{:-<10}",
        "", "", "", "", "", ""
    );
    println!(
        "{:<16} | {:>6} | {:>6} | {:>6} | {:>9.2} s | {:>8.2} s",
        "TOTAL (wall)",
        total_passed,
        total_failed,
        total_harnesses,
        overall_max,
        total_wall_verify_secs
    );
}

pub fn run(
    root: &Path,
    args: impl Iterator<Item = String>,
) -> Result<(), Box<dyn std::error::Error>> {
    let opts = parse_args(args)?;
    let first_verify_start = Mutex::new(None);
    let wall_fallback = Instant::now();

    // When running `od-proto` alongside other crates, overlap `od-proto`'s CBMC phase
    // with the remaining crates in a second lane so idle cores during `od-proto`'s tail
    // verify the rest of the workspace within the 3-minute total budget.
    let mut reports: Vec<CrateReport> =
        if opts.crates.len() > 1 && opts.crates.iter().any(|c| c == "od-proto") {
            let others: Vec<&str> = opts
                .crates
                .iter()
                .filter(|c| c.as_str() != "od-proto")
                .map(String::as_str)
                .collect();
            let avail = std::thread::available_parallelism()
                .map(usize::from)
                .unwrap_or(opts.jobs);
            let proto_jobs = if opts.jobs_explicit {
                opts.jobs
            } else if avail >= 16 {
                12
            } else {
                opts.jobs
            };
            let others_jobs = if opts.jobs_explicit {
                (opts.jobs / 2).max(1)
            } else {
                4
            };
            let (proto_res, others_res) = std::thread::scope(|s| {
                let proto_handle =
                    s.spawn(|| run_crate(root, "od-proto", proto_jobs, &first_verify_start));
                let others_handle = s.spawn(|| {
                    let mut acc = Vec::with_capacity(others.len());
                    for name in others {
                        acc.push(run_crate(root, name, others_jobs, &first_verify_start)?);
                    }
                    Ok::<Vec<CrateReport>, String>(acc)
                });
                (
                    proto_handle.join().expect("od-proto thread panicked"),
                    others_handle.join().expect("other crates thread panicked"),
                )
            });
            let mut combined = Vec::with_capacity(opts.crates.len());
            combined.push(proto_res?);
            combined.extend(others_res?);
            combined
        } else {
            let mut acc = Vec::with_capacity(opts.crates.len());
            for crate_name in &opts.crates {
                acc.push(run_crate(root, crate_name, opts.jobs, &first_verify_start)?);
            }
            acc
        };

    let total_wall_verify_secs = first_verify_start
        .into_inner()
        .ok()
        .flatten()
        .map(|t| t.elapsed())
        .unwrap_or_else(|| wall_fallback.elapsed())
        .as_secs_f64();

    // Re-measure any borderline non-exempt harness at `-j4` when running with `jobs > 4`
    // under `--check-budgets` so contention does not cause false positives.
    if opts.check_budgets && opts.jobs > 4 {
        for report in &mut reports {
            for h in &mut report.harnesses {
                if h.verify_secs > PER_HARNESS_BUDGET_SECS
                    && !is_documented_exception(&report.crate_name, &h.harness)
                {
                    h.verify_secs = recheck_harness_at_j4(root, &report.crate_name, &h.harness)?;
                }
            }
        }
    }

    print_summary_table(&reports, total_wall_verify_secs);

    if opts.check_budgets {
        if let Err(violations) = check_budgets(&reports, total_wall_verify_secs) {
            return Err(format!(
                "Kani budget check failed:\n  - {}",
                violations.join("\n  - ")
            )
            .into());
        }
        println!(
            "Kani budgets satisfied (per-harness <= {:.0}s at -j4 outside {} documented exceptions, total verify {:.2}s <= {:.0}s).",
            PER_HARNESS_BUDGET_SECS,
            DOCUMENTED_HARNESS_EXCEPTIONS.len(),
            total_wall_verify_secs,
            TOTAL_VERIFY_BUDGET_SECS
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_args_supports_all_fast_crate_jobs_and_check_budgets() {
        let def = parse_args(std::iter::empty()).unwrap();
        assert_eq!(def.crates.len(), VERIFIED_CRATES.len());
        assert_eq!(def.jobs, 10);
        assert!(!def.check_budgets);

        let fast = parse_args(
            ["--fast", "-j", "4", "--check-budgets"]
                .into_iter()
                .map(str::to_owned),
        )
        .unwrap();
        assert_eq!(fast.crates.len(), FAST_CRATES.len());
        assert!(!fast.crates.iter().any(|c| c == "od-proto"));
        assert_eq!(fast.jobs, 4);
        assert!(fast.check_budgets);

        let single =
            parse_args(["--crate", "od-ota", "-j2"].into_iter().map(str::to_owned)).unwrap();
        assert_eq!(single.crates, vec!["od-ota"]);
        assert_eq!(single.jobs, 2);

        assert!(parse_args(["--all", "--fast"].into_iter().map(str::to_owned)).is_err());
        assert!(parse_args(["--crate", "nonexistent"].into_iter().map(str::to_owned)).is_err());
        assert!(parse_args(["-j", "0"].into_iter().map(str::to_owned)).is_err());
    }

    #[test]
    fn terse_parser_handles_threaded_and_single_threaded_output() {
        let threaded = "\
Thread 8: Checking harness wire::kani_proofs::proof_a...
Thread 5: Checking harness wire::kani_proofs::proof_b...
Thread 8: 
VERIFICATION RESULT:
 ** 0 of 613 failed (5 unreachable)

VERIFICATION:- SUCCESSFUL
Verification Time: 2.1034067s

Thread 5: 
VERIFICATION RESULT:
 ** 1 of 706 failed

VERIFICATION:- FAILED
Verification Time: 4.5s

Manual Harness Summary:
Complete - 1 successfully verified harnesses, 1 failures, 2 total.
";
        let mut parser = TerseParser::default();
        for line in threaded.lines() {
            parser.feed_line(line);
        }
        let report = parser.finish("od-ota", 4.6);
        assert_eq!(report.passed, 1);
        assert_eq!(report.failed, 1);
        assert_eq!(report.total, 2);
        assert_eq!(report.harnesses.len(), 2);
        assert_eq!(report.harnesses[0].harness, "wire::kani_proofs::proof_a");
        assert!(!report.harnesses[0].failed);
        assert!((report.harnesses[0].verify_secs - 2.1034067).abs() < 1e-6);
        assert_eq!(report.harnesses[1].harness, "wire::kani_proofs::proof_b");
        assert!(report.harnesses[1].failed);
        assert!((report.harnesses[1].verify_secs - 4.5).abs() < 1e-6);

        let single = "\
Checking harness budget::proof_one...
VERIFICATION:- SUCCESSFUL
Verification Time: 0.75s
Complete - 1 successfully verified harnesses, 0 failures, 1 total.
";
        let mut parser = TerseParser::default();
        for line in single.lines() {
            parser.feed_line(line);
        }
        let report = parser.finish("od-proto", 0.8);
        assert_eq!(report.passed, 1);
        assert_eq!(report.total, 1);
        assert_eq!(report.harnesses[0].harness, "budget::proof_one");
    }

    #[test]
    fn check_budgets_allows_documented_exceptions_and_rejects_synthetic_violations() {
        let ok_reports = vec![CrateReport {
            crate_name: "od-proto".into(),
            passed: 2,
            failed: 0,
            total: 2,
            wall_verify_secs: 45.0,
            harnesses: vec![
                HarnessTiming {
                    harness:
                        "pipe_receiver::kani_proofs::proof_pipe_receiver_sr_hole_fill_drains_k1"
                            .into(),
                    verify_secs: 44.16,
                    failed: false,
                },
                HarnessTiming {
                    harness: "budget::kani_proofs::proof_frame_budget".into(),
                    verify_secs: 0.57,
                    failed: false,
                },
            ],
        }];
        assert!(check_budgets(&ok_reports, 45.0).is_ok());

        // Synthetic per-harness violation (> 30s on non-exempt harness).
        let slow_harness = vec![CrateReport {
            crate_name: "od-host".into(),
            passed: 1,
            failed: 0,
            total: 1,
            wall_verify_secs: 31.2,
            harnesses: vec![HarnessTiming {
                harness: "coordinator::turn::proof_synthetic_slow".into(),
                verify_secs: 31.2,
                failed: false,
            }],
        }];
        let err = check_budgets(&slow_harness, 31.2).unwrap_err();
        assert_eq!(err.len(), 1);
        assert!(err[0].contains("exceeds 30s per-harness budget"));

        // Synthetic total suite budget violation (> 180s).
        let err = check_budgets(&ok_reports, 180.5).unwrap_err();
        assert_eq!(err.len(), 1);
        assert!(err[0].contains("exceeds 180s workspace budget"));

        // Synthetic 0-harness crate violation.
        let empty = vec![CrateReport {
            crate_name: "od-ota".into(),
            passed: 0,
            failed: 0,
            total: 0,
            wall_verify_secs: 0.1,
            harnesses: vec![],
        }];
        let err = check_budgets(&empty, 0.1).unwrap_err();
        assert_eq!(err.len(), 1);
        assert!(err[0].contains("0 Kani harnesses found"));
    }

    #[test]
    fn build_kani_command_enables_all_features_for_od_ota() {
        let root = Path::new(".");
        let ota_cmd = build_kani_command(root, "od-ota", 10, None);
        let ota_args: Vec<&str> = ota_cmd
            .get_args()
            .map(|a| a.to_str().expect("utf8 arg"))
            .collect();
        assert_eq!(
            ota_args,
            [
                "kani",
                "-p",
                "od-ota",
                "--all-features",
                "--output-format",
                "terse",
                "-j",
                "10"
            ]
        );

        let proto_cmd = build_kani_command(root, "od-proto", 4, Some("proof_x"));
        let proto_args: Vec<&str> = proto_cmd
            .get_args()
            .map(|a| a.to_str().expect("utf8 arg"))
            .collect();
        assert_eq!(
            proto_args,
            [
                "kani",
                "-p",
                "od-proto",
                "--harness",
                "proof_x",
                "--output-format",
                "terse",
                "-j",
                "4"
            ]
        );

        let bridge_cmd = build_kani_command(root, "od-bridge", 4, None);
        assert_eq!(bridge_cmd.get_program().to_str(), Some("kani"));
    }
}
