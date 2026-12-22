# `od-deicide` Architecture

**Single source of truth** — [Production checks](src/main.rs) determine what the tool enforces. Fixtures demonstrate the boundary. The README describes coverage and limitations.

Follows the [repository architecture and ownership registry rule](../../AGENTS.md#architecture-and-ownership-registry), [crate AGENTS.md](AGENTS.md), and [README.md](README.md).

`od-deicide` (`tools/deicide`) is a standalone, workspace-excluded (`[workspace]`) Rust AST boundary checker enforcing rule `OD159-GATT`: all production calls/imports of raw GATT notification/indication APIs (`notify_raw`, `notify`, `indicate_raw`, `indicate`) inside `crates/od-device-ble/src` must live exclusively in `crates/od-device-ble/src/gatt_reply.rs`. It is invoked directly by developers and by [../../scripts/quality-gate.sh](../../scripts/quality-gate.sh) in `pre-commit` (staged-snapshot mode), `pre-push`, and `ci`.

## Ownership Registry

| Responsibility / Resource | Authoritative Owner | State Owned | Writers | Callers / Readers / External Effects |
| --- | --- | --- | --- | --- |
| Rule target constants & CLI exit policy | [src/main.rs](src/main.rs#L12-L20), [src/main.rs](src/main.rs#L244-L275) (`SOURCE`, `OWNER`, `OWNER_APIS`, `EXCEPTIONS_FILE`, `RULE`, `main`) | Stateless CLI flags (`advisory: bool`, `root: PathBuf`) | None | Parses `[--advisory] [repo-root]`, prints diagnostics to `stderr`, returns `ExitCode::SUCCESS` or `ExitCode::FAILURE` |
| Owner file & required top-level API verification | [src/main.rs](src/main.rs#L194-L214) (`check`) | Stateless read-only AST check | None | Verifies `crates/od-device-ble/src/gatt_reply.rs` exists and defines non-test top-level functions `try_notify_bounded`, `notify_or_teardown`, and `seal_and_notify_or_teardown`; hard error if violated |
| Rust AST visitor for forbidden GATT sends | [src/main.rs](src/main.rs#L74-L152) (`RawNotifyCalls`, `calls`, `is_forbidden_gatt_send`, `test_only`, `cfg_meta_is_test`) | Ephemeral per-file `Vec<(usize, usize)>` of `(line, column)` spans | `RawNotifyCalls::record` during `syn::visit::Visit` | Scans method calls (`ExprMethodCall`), path expressions (`ExprPath`), and `use` imports/renames (`UseName`, `UseRename`); skips `#[test]`, `#[cfg(test)]`, and `#[cfg(all(test, ...))]` modules, functions, and `impl` blocks |
| Recursive BLE source walker & finding formatter | [src/main.rs](src/main.rs#L22-L37), [src/main.rs](src/main.rs#L154-L192) (`scan`, `Finding`) | Ephemeral `Vec<Finding>` | `scan` | Sorted walk over `crates/od-device-ble/src`, skipping `gatt_reply.rs` and `generated`/`vendor`/`target`/`build` dirs |
| Scoped exception ledger & stale-exception detector | [src/main.rs](src/main.rs#L39-L72), [src/main.rs](src/main.rs#L216-L242) (`ExceptionEntry`, `parse_exceptions`), [exceptions.txt](exceptions.txt) | `Vec<ExceptionEntry>` with per-entry `matched: bool` | `check` sets `matched = true` when `(rule, rel_path)` suppresses a live finding | Suppresses documented exceptions in `exceptions.txt`; emits `STALE-EXCEPTION` when an entry matches zero live violations; malformed entries fail loudly |
| Staged-snapshot pre-commit harness (external caller) | [../../scripts/quality-gate.sh](../../scripts/quality-gate.sh#L21-L39) (`run_deicide_pre_commit`) | Temporary index checkout directory (removed on return) | `git checkout-index` | Runs `od-deicide` against the exact staged snapshot when partial staging exists; defers to CI if `tools/deicide` itself has unstaged edits |

## Architecture Diagram

```mermaid
flowchart LR
    CLI["CLI / scripts/quality-gate.sh"]
    OwnerFile["crates/od-device-ble/src/gatt_reply.rs"]
    BleSrc["crates/od-device-ble/src/**/*.rs"]
    ExcFile["tools/deicide/exceptions.txt"]

    Main["main (--advisory, repo-root)"]
    Check["check (owner API check + exception matcher)"]
    Scan["scan + RawNotifyCalls (syn AST visitor)"]
    ExcParser["parse_exceptions (5-field validator)"]

    CLI --> Main
    Main --> Check
    OwnerFile -->|"verify 3 top-level fns"| Check
    ExcFile --> ExcParser
    ExcParser --> Check
    BleSrc -->|"non-owner .rs files"| Scan
    Scan -->|"Vec<Finding>"| Check
    Check -->|"findings / STALE-EXCEPTION / hard error"| Main
```

## Execution & Exit-Code Transitions

| Phase | Failure / Finding Condition | Default Mode Exit | `--advisory` Mode Exit |
| --- | --- | --- | --- |
| CLI arg parsing | Extra positional args | `FAILURE` | `FAILURE` |
| Owner verification | Missing `gatt_reply.rs`, parse error, or missing non-test `try_notify_bounded` / `notify_or_teardown` / `seal_and_notify_or_teardown` | `FAILURE` (`Err`) | `FAILURE` (`Err`) |
| Exception parsing | Malformed line in `exceptions.txt` (not 5 non-empty pipe-separated fields) | `FAILURE` (`Err`) | `FAILURE` (`Err`) |
| Source AST scan | Unsuppressed `OD159-GATT` finding in non-owner `.rs` file | `FAILURE` (`Ok(non-empty)`) | `SUCCESS` (prints diagnostics) |
| Stale-exception check | Any `exceptions.txt` entry matched 0 live violations (`STALE-EXCEPTION`) | `FAILURE` (`Ok(non-empty)`) | `SUCCESS` (prints diagnostics) |
| Clean run | Owner valid, exceptions valid, 0 unsuppressed findings, 0 stale exceptions | `SUCCESS` | `SUCCESS` |

## Invariants, Evidence & Gaps

| Invariant | Enforcement | Evidence |
| --- | --- | --- |
| Comments, string literals, and `#[test]` / `#[cfg(test)]` / `#[cfg(all(test, ...))]` items are ignored; direct calls, UFCS paths, and `use` imports/renames are caught | `syn` AST `Visit` implementation in `RawNotifyCalls` | [src/main.rs](src/main.rs#L281-L309) (`rust_syntax_distinguishes_calls_from_text_and_test_mocks`) |
| Owner file must exist and expose all 3 non-test top-level APIs; sibling files calling forbidden names fail | `check` AST inspection + directory scan | [src/main.rs](src/main.rs#L329-L361) (`owner_is_allowed_and_sibling_is_rejected`) |
| Valid exceptions suppress matching violations; stale or malformed exceptions fail loudly | `parse_exceptions` + `matched` tracking in `check` | [src/main.rs](src/main.rs#L363-L398) (`exceptions_suppress_matching_violations_and_reject_stale_or_malformed_entries`) |
| Partial staging in `pre-commit` cannot hide staged violations or owner deletions | Index checkout in `scripts/quality-gate.sh` | [../../scripts/test_quality_gate_deicide.sh](../../scripts/test_quality_gate_deicide.sh) (5 regression cases) |

### Known Gaps & Follow-Ups
- **Syntactic scope only** (also documented in [README.md](README.md#L18-L24)): does not expand macros, resolve Rust types/traits, or inspect generated code. Any unrelated method/function named `notify`, `notify_raw`, `indicate`, or `indicate_raw` in `crates/od-device-ble/src` outside `gatt_reply.rs` will be flagged.
- **Conditional compilation edge cases**: `cfg_meta_is_test` recognizes `#[cfg(test)]` and `#[cfg(all(test, ...))]`, but not nested `any(...)` / `not(...)` or `#[cfg_attr(...)]`.
- **Behavioral enforcement lives elsewhere**: `od-deicide` proves only the source-level call boundary; runtime GATT capacity, subscription, and deadline invariants are owned and proved in `crates/od-device-ble/src/gatt_reply.rs`.
