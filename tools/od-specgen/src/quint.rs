use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::Instant,
};

/// Pinned Quint npm package used via `npx` when no local `quint` binary is on `PATH`.
pub const QUINT_PKG: &str = "@informalsystems/quint@0.35.0";

/// Generated constants file under `specs/` that is imported by specs rather than verified directly.
pub const EXCLUDED_SPEC_FILE: &str = "generated_constants.qnt";

/// Filename suffix for Quint ITF replay integration tests under `crates/od-host/tests/`.
pub const REPLAY_TEST_SUFFIX: &str = "quint_itf_replay.rs";

const QUINT_USAGE: &str =
    "Usage: cargo xtask quint [--typecheck | --verify | --replay | --all] [--spec <name>]...";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuintMode {
    Typecheck,
    Verify,
    Replay,
    All,
}

impl QuintMode {
    pub const fn runs_typecheck(self) -> bool {
        matches!(self, Self::Typecheck | Self::All)
    }

    pub const fn runs_verify(self) -> bool {
        matches!(self, Self::Verify | Self::All)
    }

    pub const fn runs_replay(self) -> bool {
        matches!(self, Self::Replay | Self::All)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuintArgs {
    pub mode: QuintMode,
    pub specs: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuintRunner {
    LocalBinary,
    Npx,
}

impl QuintRunner {
    fn base_command(self, root: &Path) -> Command {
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpecEntry {
    pub name: String,
    pub rel_path: PathBuf,
}

#[derive(Clone, Debug)]
struct StepTiming {
    phase: &'static str,
    target: String,
    elapsed_secs: f64,
}

pub fn parse_args(args: impl Iterator<Item = String>) -> Result<QuintArgs, String> {
    let mut mode: Option<QuintMode> = None;
    let mut specs: Vec<String> = Vec::new();

    let mut iter = args.peekable();
    while let Some(arg) = iter.next() {
        let next_mode = match arg.as_str() {
            "--typecheck" => Some(QuintMode::Typecheck),
            "--verify" => Some(QuintMode::Verify),
            "--replay" => Some(QuintMode::Replay),
            "--all" => Some(QuintMode::All),
            "--spec" => {
                let raw = iter
                    .next()
                    .ok_or_else(|| format!("missing spec name after --spec\n{QUINT_USAGE}"))?;
                let normalized = raw.strip_suffix(".qnt").unwrap_or(&raw).to_owned();
                if normalized.is_empty() {
                    return Err(format!("empty spec name after --spec\n{QUINT_USAGE}"));
                }
                if !specs.contains(&normalized) {
                    specs.push(normalized);
                }
                None
            }
            other => {
                return Err(format!("unknown argument {other:?}\n{QUINT_USAGE}"));
            }
        };

        if let Some(m) = next_mode {
            if mode.is_some() {
                return Err(format!(
                    "cannot combine multiple mode flags (--typecheck, --verify, --replay, --all)\n{QUINT_USAGE}"
                ));
            }
            mode = Some(m);
        }
    }

    Ok(QuintArgs {
        mode: mode.unwrap_or(QuintMode::All),
        specs,
    })
}

/// Discover all standalone Quint specs under `specs/` (excluding `generated_constants.qnt`),
/// sorted deterministically by spec name.
pub fn discover_specs(specs_dir: &Path) -> Result<Vec<SpecEntry>, String> {
    let entries = fs::read_dir(specs_dir)
        .map_err(|err| format!("failed to read {}: {err}", specs_dir.display()))?;
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry
            .map_err(|err| format!("failed to read entry in {}: {err}", specs_dir.display()))?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !file_name.ends_with(".qnt") || file_name == EXCLUDED_SPEC_FILE {
            continue;
        }
        let name = file_name
            .strip_suffix(".qnt")
            .unwrap_or(file_name)
            .to_owned();
        found.push(SpecEntry {
            name,
            rel_path: Path::new("specs").join(file_name),
        });
    }
    found.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(found)
}

/// Discover all Quint ITF replay integration tests under `crates/od-host/tests/`
/// matching `*quint_itf_replay.rs`, sorted deterministically by Cargo test target name.
pub fn discover_replay_tests(tests_dir: &Path) -> Result<Vec<String>, String> {
    let entries = fs::read_dir(tests_dir)
        .map_err(|err| format!("failed to read {}: {err}", tests_dir.display()))?;
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry
            .map_err(|err| format!("failed to read entry in {}: {err}", tests_dir.display()))?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !file_name.ends_with(REPLAY_TEST_SUFFIX) {
            continue;
        }
        if let Some(stem) = file_name.strip_suffix(".rs") {
            found.push(stem.to_owned());
        }
    }
    found.sort();
    Ok(found)
}

/// Filter discovered specs according to user-supplied `--spec` names, preserving requested order.
pub fn select_specs(
    discovered: &[SpecEntry],
    requested: &[String],
) -> Result<Vec<SpecEntry>, String> {
    if requested.is_empty() {
        return Ok(discovered.to_vec());
    }
    let mut selected = Vec::with_capacity(requested.len());
    for name in requested {
        match discovered.iter().find(|s| s.name == *name) {
            Some(entry) => selected.push(entry.clone()),
            None => {
                let available: Vec<&str> = discovered.iter().map(|s| s.name.as_str()).collect();
                return Err(format!(
                    "unknown Quint spec {:?} (available under specs/: {})",
                    name,
                    available.join(", ")
                ));
            }
        }
    }
    Ok(selected)
}

/// Return true if a Cargo integration test target name corresponds to the given spec name.
///
/// Supports both the standard `<spec>_quint_itf_replay` naming convention and the legacy
/// `opendisplay` -> `quint_itf_replay` and `connections` -> `od102_quint_itf_replay` targets.
pub fn replay_test_matches_spec(test_name: &str, spec_name: &str) -> bool {
    if test_name == format!("{spec_name}_quint_itf_replay") {
        return true;
    }
    matches!(
        (spec_name, test_name),
        ("opendisplay", "quint_itf_replay") | ("connections", "od102_quint_itf_replay")
    )
}

/// Filter discovered replay tests according to user-supplied `--spec` names.
pub fn select_replay_tests(discovered: &[String], requested_specs: &[String]) -> Vec<String> {
    if requested_specs.is_empty() {
        return discovered.to_vec();
    }
    discovered
        .iter()
        .filter(|test_name| {
            requested_specs
                .iter()
                .any(|spec| replay_test_matches_spec(test_name, spec))
        })
        .cloned()
        .collect()
}

pub fn build_typecheck_command(runner: QuintRunner, root: &Path, spec_rel_path: &Path) -> Command {
    let mut cmd = runner.base_command(root);
    cmd.arg("typecheck").arg(spec_rel_path);
    cmd
}

pub fn build_verify_command(runner: QuintRunner, root: &Path, spec_rel_path: &Path) -> Command {
    let mut cmd = runner.base_command(root);
    cmd.arg("verify").arg(spec_rel_path).arg("--backend=tlc");
    cmd
}

pub fn build_replay_command(root: &Path, test_name: &str) -> Command {
    let mut cmd = Command::new("cargo");
    cmd.current_dir(root)
        .env("OD_REQUIRE_QUINT", "1")
        .env("OD23_REQUIRE_QUINT", "1")
        .env("OD102_REQUIRE_QUINT", "1")
        .args(["test", "-p", "od-host", "--test", test_name, "--locked"]);
    cmd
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

fn run_step(
    cmd: &mut Command,
    phase: &'static str,
    target: &str,
) -> Result<StepTiming, Box<dyn std::error::Error>> {
    println!("=== quint {phase}: {target} ===");
    let start = Instant::now();
    let status = cmd
        .status()
        .map_err(|err| format!("failed to spawn quint {phase} for `{target}`: {err}"))?;
    let elapsed_secs = start.elapsed().as_secs_f64();
    if !status.success() {
        return Err(format!(
            "quint {phase} for `{target}` failed with status {status} ({elapsed_secs:.2}s)"
        )
        .into());
    }
    println!("  -> ok ({elapsed_secs:.2}s)");
    Ok(StepTiming {
        phase,
        target: target.to_owned(),
        elapsed_secs,
    })
}

fn print_summary(timings: &[StepTiming], total_secs: f64) {
    println!("\n=== Quint Summary ===");
    println!("{:<10} | {:<32} | {:>10}", "Phase", "Target", "Time (s)");
    println!("{:-<10}-+-{:-<32}-+-{:-<10}", "", "", "");
    for t in timings {
        println!(
            "{:<10} | {:<32} | {:>8.2} s",
            t.phase, t.target, t.elapsed_secs
        );
    }
    println!("{:-<10}-+-{:-<32}-+-{:-<10}", "", "", "");
    println!("{:<10} | {:<32} | {:>8.2} s", "TOTAL", "", total_secs);
}

pub fn run(
    root: &Path,
    args: impl Iterator<Item = String>,
) -> Result<(), Box<dyn std::error::Error>> {
    let opts = parse_args(args)?;
    let discovered_specs = discover_specs(&root.join("specs"))?;
    let selected_specs = select_specs(&discovered_specs, &opts.specs)?;
    if selected_specs.is_empty() && (opts.mode.runs_typecheck() || opts.mode.runs_verify()) {
        return Err("no Quint specs found under specs/".into());
    }

    let runner = if opts.mode.runs_typecheck() || opts.mode.runs_verify() {
        Some(detect_quint_runner(root)?)
    } else {
        None
    };

    let wall_start = Instant::now();
    let mut timings = Vec::new();

    if opts.mode.runs_typecheck() {
        let runner = runner.expect("runner detected for typecheck");
        for spec in &selected_specs {
            let mut cmd = build_typecheck_command(runner, root, &spec.rel_path);
            timings.push(run_step(&mut cmd, "typecheck", &spec.name)?);
        }
    }

    if opts.mode.runs_verify() {
        let runner = runner.expect("runner detected for verify");
        for spec in &selected_specs {
            let mut cmd = build_verify_command(runner, root, &spec.rel_path);
            timings.push(run_step(&mut cmd, "verify", &spec.name)?);
        }
    }

    if opts.mode.runs_replay() {
        let discovered_replays = discover_replay_tests(&root.join("crates/od-host/tests"))?;
        let selected_replays = select_replay_tests(&discovered_replays, &opts.specs);
        if selected_replays.is_empty() {
            if opts.mode == QuintMode::Replay || opts.specs.is_empty() {
                return Err(format!(
                    "no Quint ITF replay tests found matching {:?} under crates/od-host/tests/",
                    opts.specs
                )
                .into());
            }
            println!(
                "=== quint replay: no paired *quint_itf_replay.rs test found for {:?} ===",
                opts.specs
            );
        } else {
            for test_name in &selected_replays {
                let mut cmd = build_replay_command(root, test_name);
                timings.push(run_step(&mut cmd, "replay", test_name)?);
            }
        }
    }

    print_summary(&timings, wall_start.elapsed().as_secs_f64());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "od-specgen-quint-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn parse_args_defaults_to_all_and_accepts_modes_and_specs() {
        let def = parse_args(std::iter::empty()).unwrap();
        assert_eq!(def.mode, QuintMode::All);
        assert!(def.specs.is_empty());
        assert!(def.mode.runs_typecheck());
        assert!(def.mode.runs_verify());
        assert!(def.mode.runs_replay());

        let tc = parse_args(
            [
                "--typecheck",
                "--spec",
                "opendisplay",
                "--spec",
                "connections.qnt",
                "--spec",
                "opendisplay",
            ]
            .into_iter()
            .map(str::to_owned),
        )
        .unwrap();
        assert_eq!(tc.mode, QuintMode::Typecheck);
        assert_eq!(tc.specs, vec!["opendisplay", "connections"]);
        assert!(tc.mode.runs_typecheck());
        assert!(!tc.mode.runs_verify());
        assert!(!tc.mode.runs_replay());

        let verify = parse_args(["--verify"].into_iter().map(str::to_owned)).unwrap();
        assert_eq!(verify.mode, QuintMode::Verify);
        assert!(!verify.mode.runs_typecheck());
        assert!(verify.mode.runs_verify());
        assert!(!verify.mode.runs_replay());

        let replay =
            parse_args(["--replay", "--spec", "ota"].into_iter().map(str::to_owned)).unwrap();
        assert_eq!(replay.mode, QuintMode::Replay);
        assert_eq!(replay.specs, vec!["ota"]);
        assert!(!replay.mode.runs_typecheck());
        assert!(!replay.mode.runs_verify());
        assert!(replay.mode.runs_replay());
    }

    #[test]
    fn parse_args_rejects_conflicting_modes_and_invalid_inputs() {
        assert!(parse_args(["--typecheck", "--verify"].into_iter().map(str::to_owned)).is_err());
        assert!(parse_args(["--all", "--replay"].into_iter().map(str::to_owned)).is_err());
        assert!(parse_args(["--spec"].into_iter().map(str::to_owned)).is_err());
        assert!(parse_args(["--spec", ""].into_iter().map(str::to_owned)).is_err());
        assert!(parse_args(["--unknown"].into_iter().map(str::to_owned)).is_err());
    }

    #[test]
    fn discover_specs_excludes_generated_constants_and_non_qnt_files() {
        let dir = unique_temp_dir("specs");
        for name in [
            "generated_constants.qnt",
            "opendisplay.qnt",
            "connections.qnt",
            "ota.qnt",
            "config_store.qnt",
            "sec2_claim.qnt",
            "README.md",
            "rodie_extensions.yaml",
        ] {
            fs::write(dir.join(name), "// fixture\n").unwrap();
        }
        fs::create_dir_all(dir.join("nested.qnt")).unwrap();

        let specs = discover_specs(&dir).unwrap();
        let names: Vec<&str> = specs.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "config_store",
                "connections",
                "opendisplay",
                "ota",
                "sec2_claim"
            ]
        );
        assert_eq!(specs[0].rel_path, PathBuf::from("specs/config_store.qnt"));

        let selected = select_specs(
            &specs,
            &["opendisplay".to_owned(), "connections".to_owned()],
        )
        .unwrap();
        assert_eq!(
            selected.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            vec!["opendisplay", "connections"]
        );

        let err = select_specs(&specs, &["generated_constants".to_owned()]).unwrap_err();
        assert!(err.contains("unknown Quint spec"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn discover_replay_tests_and_filter_by_spec() {
        let dir = unique_temp_dir("replays");
        for name in [
            "quint_itf_replay.rs",
            "od102_quint_itf_replay.rs",
            "ota_quint_itf_replay.rs",
            "config_store_quint_itf_replay.rs",
            "sec2_claim_quint_itf_replay.rs",
            "coordinator.rs",
            "pipe_stream.rs",
        ] {
            fs::write(dir.join(name), "// fixture\n").unwrap();
        }

        let tests = discover_replay_tests(&dir).unwrap();
        assert_eq!(
            tests,
            vec![
                "config_store_quint_itf_replay",
                "od102_quint_itf_replay",
                "ota_quint_itf_replay",
                "quint_itf_replay",
                "sec2_claim_quint_itf_replay",
            ]
        );

        assert_eq!(
            select_replay_tests(&tests, &["opendisplay".to_owned()]),
            vec!["quint_itf_replay"]
        );
        assert_eq!(
            select_replay_tests(&tests, &["connections".to_owned()]),
            vec!["od102_quint_itf_replay"]
        );
        assert_eq!(
            select_replay_tests(&tests, &["ota".to_owned(), "sec2_claim".to_owned()]),
            vec!["ota_quint_itf_replay", "sec2_claim_quint_itf_replay"]
        );
        assert_eq!(select_replay_tests(&tests, &[]), tests);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn command_builders_construct_expected_invocations_and_env() {
        let root = Path::new("/workspace");
        let spec = Path::new("specs/opendisplay.qnt");

        let local_tc = build_typecheck_command(QuintRunner::LocalBinary, root, spec);
        assert_eq!(local_tc.get_program(), OsStr::new("quint"));
        let local_tc_args: Vec<&str> = local_tc
            .get_args()
            .map(|a| a.to_str().expect("utf8"))
            .collect();
        assert_eq!(local_tc_args, ["typecheck", "specs/opendisplay.qnt"]);

        let npx_verify = build_verify_command(QuintRunner::Npx, root, spec);
        assert_eq!(npx_verify.get_program(), OsStr::new("npx"));
        let npx_verify_args: Vec<&str> = npx_verify
            .get_args()
            .map(|a| a.to_str().expect("utf8"))
            .collect();
        assert_eq!(
            npx_verify_args,
            [
                "--yes",
                "--package",
                QUINT_PKG,
                "quint",
                "verify",
                "specs/opendisplay.qnt",
                "--backend=tlc",
            ]
        );

        let replay = build_replay_command(root, "ota_quint_itf_replay");
        assert_eq!(replay.get_program(), OsStr::new("cargo"));
        let replay_args: Vec<&str> = replay
            .get_args()
            .map(|a| a.to_str().expect("utf8"))
            .collect();
        assert_eq!(
            replay_args,
            [
                "test",
                "-p",
                "od-host",
                "--test",
                "ota_quint_itf_replay",
                "--locked",
            ]
        );
        let envs: Vec<(&str, Option<&str>)> = replay
            .get_envs()
            .map(|(k, v)| (k.to_str().expect("utf8"), v.and_then(|s| s.to_str())))
            .collect();
        assert!(envs.contains(&("OD_REQUIRE_QUINT", Some("1"))));
        assert!(envs.contains(&("OD23_REQUIRE_QUINT", Some("1"))));
        assert!(envs.contains(&("OD102_REQUIRE_QUINT", Some("1"))));
    }
}
