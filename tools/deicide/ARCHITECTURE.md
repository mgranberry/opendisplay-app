# `od-deicide` Architecture

**Single source of truth** — [Production checks](src/main.rs) determine what the tool enforces. Fixtures demonstrate the boundary. The README describes coverage and limitations.

Follows the [repository architecture and ownership registry rule](../../AGENTS.md#architecture-and-ownership-registry), [crate AGENTS.md](AGENTS.md), and [README.md](README.md).

`od-deicide` (`tools/deicide`) is a standalone, workspace-excluded (`[workspace]`) Rust AST and manifest boundary checker enforcing four repository-wide ownership rules:
1. **`OD159-GATT`**: all production calls/imports of raw GATT notification/indication APIs (`notify_raw`, `notify`, `indicate_raw`, `indicate`) inside `crates/od-device-ble/src` must live exclusively in `crates/od-device-ble/src/gatt_reply.rs`.
2. **`OD193-CRYPTO`**: embedded crates (`devices/*`) must never reference software crypto (`SoftwareAes128`, `Sha256` on hardware-SHA targets) or on-chip software self-tests outside tests, and scattered `sw-*`/`hw-*` feature flags or unguarded bare-metal `aes` dependencies are forbidden across `crates/od-*`, `devices/*`, and `vendor/trouble-host/Cargo.toml`.
3. **`OD192-DORMANT`**: board crates (`devices/*` excluding platform `od-*` and `*-boot` crates) must never call raw `Qspi::new*` or `Saadc::new*` HAL constructors directly outside tests (requiring `Dormant*` wrappers).
4. **`OD-EXT-WIRE`**: handwritten non-test `const CMD_*` or `const *_TLV_ID` definitions are forbidden across `crates/*/src` and `devices/*/src` outside `generated/` directories (enforcing `specs/rodie_extensions.yaml` + `cargo xtask sync-spec` as the single source of truth).

It is invoked directly by developers and by [../../scripts/quality-gate.sh](../../scripts/quality-gate.sh) in `pre-commit` (staged-snapshot mode), `pre-push`, and `ci`.

## Ownership Registry

| Responsibility / Resource | Authoritative Owner | State Owned | Writers | Callers / Readers / External Effects |
| --- | --- | --- | --- | --- |
| Rule target constants & CLI exit policy | [src/main.rs](src/main.rs#L12-L47), [src/main.rs](src/main.rs#L714-L745) (`SOURCE`, `OWNER`, `OWNER_APIS`, `EXCEPTIONS_FILE`, `RULE`, `CRYPTO_RULE`, `DORMANT_RULE`, `EXT_WIRE_RULE`, `main`) | Stateless CLI flags (`advisory: bool`, `root: PathBuf`) | None | Parses `[--advisory] [repo-root]`, prints diagnostics to `stderr`, returns `ExitCode::SUCCESS` or `ExitCode::FAILURE` |
| GATT owner file & required top-level API verification (`OD159-GATT`) | [src/main.rs](src/main.rs#L636-L656) (`check`) | Stateless read-only AST check | None | Verifies `crates/od-device-ble/src/gatt_reply.rs` exists and defines non-test top-level functions `try_notify_bounded`, `seal_and_notify`, and `seal_and_notify_or_teardown`; hard error if violated |
| Rust AST visitor for forbidden GATT sends (`OD159-GATT`) | [src/main.rs](src/main.rs#L101-L185), [src/main.rs](src/main.rs#L597-L634) (`RawNotifyCalls`, `calls`, `scan`, `is_forbidden_gatt_send`, `test_only`, `cfg_meta_is_test`) | Ephemeral per-file `Vec<(usize, usize)>` of `(line, column)` spans | `RawNotifyCalls::record` during `syn::visit::Visit` | Scans method calls, path expressions, and `use` imports/renames across `crates/od-device-ble/src` (excluding `gatt_reply.rs` and test-only items) |
| Embedded HW-crypto AST & Cargo manifest boundary checks (`OD193-CRYPTO`) | [src/main.rs](src/main.rs#L187-L469) (`EmbeddedCryptoVisitor`, `scan_embedded_crypto_dir`, `check_crypto_manifests`) | Ephemeral `Vec<Finding>` | `EmbeddedCryptoVisitor` + manifest scanner | Rejects `SoftwareAes128`, boot self-tests, and software `Sha256` (on ESP32) in `devices/*/src`, plus forbidden `sw-*`/`hw-*` flags across `crates/od-*`, `devices/*`, and `vendor/trouble-host/Cargo.toml` |
| Board dormant-peripheral HAL constructor check (`OD192-DORMANT`) | [src/main.rs](src/main.rs#L471-L539) (`RawDormantHalCalls`, `scan_board_dormant_dir`) | Ephemeral `Vec<Finding>` | `RawDormantHalCalls` during `syn::visit::Visit` | Rejects raw `Qspi::new*` / `Saadc::new*` calls in board crates (`devices/*` excluding `od-*` and `*-boot`) |
| Handwritten wire opcode / FlexTLV ID check (`OD-EXT-WIRE`) | [src/main.rs](src/main.rs#L541-L595) (`HandwrittenWireExtensionConsts`, `scan_handwritten_wire_extensions`) | Ephemeral `Vec<Finding>` | `HandwrittenWireExtensionConsts` during `syn::visit::Visit` | Rejects non-test `const CMD_*` and `const *_TLV_ID` across `crates/*/src` and `devices/*/src` (skipping `generated/`) |
| Scoped exception ledger & stale-exception detector | [src/main.rs](src/main.rs#L65-L99), [src/main.rs](src/main.rs#L658-L712) (`ExceptionEntry`, `parse_exceptions`), [exceptions.txt](exceptions.txt) | `Vec<ExceptionEntry>` with per-entry `matched: bool` | `check` sets `matched = true` when `(rule, rel_path)` suppresses a live finding | Suppresses documented exceptions in `exceptions.txt`; emits `STALE-EXCEPTION` when an entry matches zero live violations; malformed entries fail loudly |
| Staged-snapshot pre-commit harness (external caller) | [../../scripts/quality-gate.sh](../../scripts/quality-gate.sh#L21-L36) (`run_deicide_pre_commit`) | Temporary index checkout directory (removed on return) | `git checkout-index` | Materializes the exact staged snapshot of `crates`, `devices`, `vendor/trouble-host/Cargo.toml`, and `tools/deicide/exceptions.txt` whenever any scanned path has staged or unstaged changes; defers to CI if `tools/deicide` itself has unstaged edits |

## Architecture Diagram

```mermaid
flowchart LR
    CLI["CLI / scripts/quality-gate.sh"]
    OwnerFile["crates/od-device-ble/src/gatt_reply.rs"]
    CratesSrc["crates/*/src/**/*.rs + Cargo.toml"]
    DevicesSrc["devices/*/src/**/*.rs + Cargo.toml"]
    VendorManifest["vendor/trouble-host/Cargo.toml"]
    ExcFile["tools/deicide/exceptions.txt"]

    Main["main (--advisory, repo-root)"]
    Check["check (rule coordinator + exception matcher)"]
    GattScan["OD159-GATT (RawNotifyCalls)"]
    CryptoScan["OD193-CRYPTO (EmbeddedCryptoVisitor + manifests)"]
    DormantScan["OD192-DORMANT (RawDormantHalCalls)"]
    ExtWireScan["OD-EXT-WIRE (HandwrittenWireExtensionConsts)"]
    ExcParser["parse_exceptions (5-field validator)"]

    CLI --> Main
    Main --> Check
    OwnerFile -->|"verify 3 top-level fns"| Check
    ExcFile --> ExcParser --> Check
    CratesSrc --> GattScan & ExtWireScan & CryptoScan
    DevicesSrc --> CryptoScan & DormantScan & ExtWireScan
    VendorManifest --> CryptoScan
    GattScan & CryptoScan & DormantScan & ExtWireScan -->|"Vec<Finding>"| Check
    Check -->|"findings / STALE-EXCEPTION / hard error"| Main
```

## Execution & Exit-Code Transitions

| Phase | Failure / Finding Condition | Default Mode Exit | `--advisory` Mode Exit |
| --- | --- | --- | --- |
| CLI arg parsing | Extra positional args | `FAILURE` | `FAILURE` |
| Owner verification | Missing `gatt_reply.rs`, parse error, or missing non-test `try_notify_bounded` / `seal_and_notify` / `seal_and_notify_or_teardown` | `FAILURE` (`Err`) | `FAILURE` (`Err`) |
| Exception parsing | Malformed line in `exceptions.txt` (not 5 non-empty pipe-separated fields) | `FAILURE` (`Err`) | `FAILURE` (`Err`) |
| Source / manifest scan | Unsuppressed `OD159-GATT`, `OD193-CRYPTO`, `OD192-DORMANT`, or `OD-EXT-WIRE` finding | `FAILURE` (`Ok(non-empty)`) | `SUCCESS` (prints diagnostics) |
| Stale-exception check | Any `exceptions.txt` entry matched 0 live violations (`STALE-EXCEPTION`) | `FAILURE` (`Ok(non-empty)`) | `SUCCESS` (prints diagnostics) |
| Clean run | Owner valid, exceptions valid, 0 unsuppressed findings, 0 stale exceptions | `SUCCESS` | `SUCCESS` |

## Invariants, Evidence & Gaps

| Invariant | Enforcement | Evidence |
| --- | --- | --- |
| Comments, string literals, and `#[test]` / `#[cfg(test)]` / `#[cfg(all(test, ...))]` items are ignored; direct calls, UFCS paths, and `use` imports/renames are caught (`OD159-GATT`) | `syn` AST `Visit` implementation in `RawNotifyCalls` | [src/main.rs](src/main.rs) (`rust_syntax_distinguishes_calls_from_text_and_test_mocks`, `owner_is_allowed_and_sibling_is_rejected`) |
| Embedded software crypto references, on-chip self-tests, and scattered `sw-*`/`hw-*` manifest flags are rejected while dev-dependencies and `esp_hal::sha::Sha256` pass (`OD193-CRYPTO`) | `EmbeddedCryptoVisitor` + `check_crypto_manifests` | [src/main.rs](src/main.rs) (`od193_rejects_embedded_software_crypto_and_scattered_cargo_flags`) |
| Board crates cannot invoke raw `Qspi::new*` / `Saadc::new*` outside `od-*` platform wrappers or tests (`OD192-DORMANT`) | `RawDormantHalCalls` AST visitor | [src/main.rs](src/main.rs) (`dormant_rule_forbids_raw_hal_constructors_in_board_crates`) |
| Handwritten `const CMD_*` / `const *_TLV_ID` items outside `generated/` or tests are rejected (`OD-EXT-WIRE`) | `HandwrittenWireExtensionConsts` AST visitor | [src/main.rs](src/main.rs) (`ext_wire_rule_forbids_handwritten_opcodes_and_tlv_ids_outside_generated`) |
| Valid exceptions suppress matching violations; stale or malformed exceptions fail loudly | `parse_exceptions` + `matched` tracking in `check` | [src/main.rs](src/main.rs) (`exceptions_suppress_matching_violations_and_reject_stale_or_malformed_entries`) |
| Partial staging in `pre-commit` cannot hide staged violations (across any of the 4 rules) or fail on unstaged working-tree edits | Full-scope index checkout in `scripts/quality-gate.sh` | [../../scripts/test_quality_gate_deicide.sh](../../scripts/test_quality_gate_deicide.sh) (7 regression cases) |

### Known Gaps & Follow-Ups
- **Syntactic scope only** (also documented in [README.md](README.md#L18-L24)): does not expand macros, resolve Rust types/traits, or inspect generated code. Any unrelated method/function named `notify`, `notify_raw`, `indicate`, or `indicate_raw` in `crates/od-device-ble/src` outside `gatt_reply.rs` will be flagged.
- **Conditional compilation edge cases**: `cfg_meta_is_test` recognizes `#[cfg(test)]` and `#[cfg(all(test, ...))]`, but not nested `any(...)` / `not(...)` or `#[cfg_attr(...)]`.
- **Behavioral enforcement lives elsewhere**: `od-deicide` proves only the source-level call boundary; runtime GATT capacity, subscription, and deadline invariants are owned and proved in `crates/od-device-ble/src/gatt_reply.rs`.
