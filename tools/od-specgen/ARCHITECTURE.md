# `od-specgen` Architecture

**Single source of truth** — [The manifest](spec-files.txt) identifies authoritative inputs and output paths. Rebuild generated files with `cargo xtask sync-spec` and detect stale copies with `cargo xtask sync-spec --check`.

Follows the [repository architecture and ownership registry rule](../../AGENTS.md#architecture-and-ownership-registry) and [crate AGENTS.md](AGENTS.md).

`od-specgen` (`tools/od-specgen`) is the workspace `xtask` binary (aliased as `cargo xtask` in [../../.cargo/config.toml](../../.cargo/config.toml)). It owns three host build/verification workflows:
1. `cargo xtask sync-spec [--check]` — deterministic code generation from pinned upstream OpenDisplay C headers, TLV YAML schema, and drive-presets JSON into `od-proto`, `od-device`, and `specs/`.
2. `cargo xtask check-stacks [--board nrf52|xiao-nrf52|xteink-x4] [--no-build]` — orchestration of embedded board ELF builds (`-Z emit-stack-sizes`) and LLVM stack-headroom audits via [../check_stack.py](../check_stack.py).
3. `cargo xtask kani [--all | --fast] [--crate <name>]... [-j <N>] [--check-budgets]` — workspace-wide Kani proof runner across all 9 verified crates with per-crate timing summaries and budget enforcement (`OD-176`).

## Ownership Registry

| Responsibility / Resource | Authoritative Owner | State Owned | Writers | Callers / Readers / External Effects |
| --- | --- | --- | --- | --- |
| CLI dispatch, path manifest & checksum verification | [src/main.rs](src/main.rs#L13-L129), [src/main.rs](src/main.rs#L244-L327) (`run`, `generate`, `spec_paths`, `check_input_hashes`, `write_or_check_artifact`), [spec-files.txt](spec-files.txt) | Stateless; embeds `spec-files.txt` at compile time | Writes 4 generated files when `check == false`; read-only when `--check` | Enforces `vendor/SHA256SUMS` in `--check` mode, rejects duplicate constants/strings across headers, diffs/writes generated artifacts; called by developers and [../../scripts/quality-gate.sh](../../scripts/quality-gate.sh) |
| Protocol header parser (`opendisplay_protocol.h`) | [src/protocol_header.rs](src/protocol_header.rs#L5-L195) (`Constants`, `parse`, `pipe_response_flags`, `parse_integer_literal`) | Stateless | None | Parses `#define` numeric/string macros, enforces wire-width bounds (`CMD_*` ≤ `u16::MAX`, `AUTH_STATUS_*`/`OD_ERR_PIPE_*`/`RESP_*` ≤ `u8::MAX`), and derives `PIPE_RESP_FLAG_*` from `CMD_PIPE_WRITE_START` doc comments |
| Shared structs header parser (`opendisplay_structs.h`) | [src/protocol_structs.rs](src/protocol_structs.rs#L5-L580) (`Constants`, `PacketSpec`, `ProtocolEnum`, `parse`, `parse_packet_specs`, `parse_packet_doc`, `parse_expression`) | Stateless | None | Parses `enum` values, `OD_*` bitwise/shift macros, and `/** @struct ... @packet ... @required @repeatable max=N */` metadata; rejects conditional declarations outside the top-level include guard and overflowing shifts |
| Wire constants & Quint emitter | [src/main.rs](src/main.rs#L84-L242) (`generate`, `emit_protocol_enum`, `common_prefix`, `rust_variant_name`, `screaming_snake_case`) | Stateless | Emits `crates/od-proto/src/generated/wire_constants.rs` and `specs/generated_constants.qnt` | Produces SHA-256 header digests, `CommandOpcode`/`PipeNackCode`/`AuthStatus` newtypes, constants, and `#[repr(u32)]` enums (`from_wire`, `TryFrom<u32>`) for `od-proto` and Quint specs |
| TLV schema codegen (`config.yaml` × `opendisplay_structs.h`) | [src/tlv.rs](src/tlv.rs#L6-L751) (`generate`, `emit_validate_reserved`, `emit_getter`, `emit_setter`, `upper_camel_case`) | Stateless | Emits `crates/od-proto/src/generated/tlv_schema.rs` | Enforces schema version `1.6`, cross-checks `@packet`/`@required`/`@repeatable`/`max_instances` between header and YAML, and emits fixed `Packet<B>` + `Ref`/`Mut` views, extended zero-copy `Packet<'a>` types, `legacy_body_len`, `PACKET_MULTIPLICITY`, `validate_known_packet_body`, `CONFIG_FIELDS`, and `#[cfg(kani)]` `symbolic` constructors |
| Drive presets codegen (`drive-presets.json`) | [src/drive_presets.rs](src/drive_presets.rs#L5-L143) (`generate`, `sanitize_const_name`, `decode_hex`) | Stateless | Emits `crates/od-device/src/generated/drive_presets.rs` | Parses panel metadata and hex packet bodies into `DrivePreset`, `DrivePresetPacket`, per-panel constants, and `ALL_PRESETS` for `od-device` |
| Embedded board stack-headroom orchestration (`check-stacks`) | [src/main.rs](src/main.rs#L329-L484) (`BOARD_STACK_SPECS`, `BoardStackSpec`, `check_stacks`, `run_checked`) | Stateless subprocess orchestrator | Spawns `python3` and `cargo` builds into `<board>/target/stack-check` | Runs [../test_check_stack.py](../test_check_stack.py), builds selected boards (`nrf52`, `xiao-nrf52`, `xteink-x4`) with `-Z emit-stack-sizes` (clearing `CARGO`/`RUSTC`/`RUSTUP_TOOLCHAIN` so per-board `rust-toolchain.toml` applies), and invokes [../check_stack.py](../check_stack.py) |
| Workspace Kani proof runner & budget gate (`kani`) | [src/kani.rs](src/kani.rs) (`VERIFIED_CRATES`, `FAST_CRATES`, `DOCUMENTED_HARNESS_EXCEPTIONS`, `parse_args`, `check_budgets`, `run`) | Stateless subprocess orchestrator & terse-output parser | Spawns `cargo kani -p <crate> --output-format terse -j <N>` | Verifies all 9 Kani-bearing crates (`od-proto`, `od-crypto-rust`, `od-device`, `od-device-net`, `od-device-ble`, `od-ota`, `od-imaging`, `od-host`, `od-bridge`), prints per-crate pass counts and wall-clock verify durations (excluding compile), and enforces `< 30 s` per-harness (outside the 4 documented `pipe_receiver` exceptions) and `< 180 s` total verify budgets under `--check-budgets`; called by [../../scripts/quality-gate.sh](../../scripts/quality-gate.sh) |

## Cross-Crate Generated Contracts ([spec-files.txt](spec-files.txt))

| Pinned Upstream Input | Generated Output | Primary Consumers |
| --- | --- | --- |
| `upstream/opendisplay-protocol/src/opendisplay_protocol.h` + `opendisplay_structs.h` | `crates/od-proto/src/generated/wire_constants.rs` | `od-proto`, `od-imaging`, `od-device`, board/host crates |
| `upstream/opendisplay-protocol/src/opendisplay_protocol.h` + `opendisplay_structs.h` | `specs/generated_constants.qnt` | Quint formal protocol models |
| `upstream/opendisplay.org/httpdocs/firmware/toolbox/config.yaml` + `opendisplay_structs.h` | `crates/od-proto/src/generated/tlv_schema.rs` | `od-proto::config`, `od-imaging::profile`, firmware/host config tools |
| `upstream/opendisplay.org/httpdocs/firmware/toolbox/drive-presets.json` | `crates/od-device/src/generated/drive_presets.rs` | `od-device` panel preset lookup |

## Architecture Diagram

```mermaid
flowchart LR
    Manifest["spec-files.txt + vendor/SHA256SUMS"]
    ProtoH["opendisplay_protocol.h"]
    StructsH["opendisplay_structs.h"]
    ConfigYaml["config.yaml (v1.6)"]
    PresetsJson["drive-presets.json"]

    Main["src/main.rs (sync-spec / check-stacks / kani)"]
    HdrParser["src/protocol_header.rs"]
    StrParser["src/protocol_structs.rs"]
    TlvGen["src/tlv.rs"]
    PresetGen["src/drive_presets.rs"]
    KaniRunner["src/kani.rs"]

    WireRs["od-proto/src/generated/wire_constants.rs"]
    TlvRs["od-proto/src/generated/tlv_schema.rs"]
    QuintOut["specs/generated_constants.qnt"]
    PresetsRs["od-device/src/generated/drive_presets.rs"]
    StackPy["tools/check_stack.py + board ELFs"]
    KaniCrates["9 verified workspace crates (cargo kani)"]

    Manifest --> Main
    ProtoH --> HdrParser
    StructsH --> StrParser
    HdrParser --> Main
    StrParser --> Main
    StrParser -->|"PacketSpec map"| TlvGen
    ConfigYaml --> TlvGen
    PresetsJson --> PresetGen

    Main --> WireRs
    Main --> QuintOut
    TlvGen --> TlvRs
    PresetGen --> PresetsRs
    Main -->|"check-stacks"| StackPy
    Main --> KaniRunner
    KaniRunner -->|"--output-format terse -j N"| KaniCrates
```

## Lifecycle & Modes

`od-specgen` is a short-lived, stateless CLI process:
- **`sync-spec` (write mode)**: parses all 4 inputs and writes all 4 outputs via `fs::write`.
- **`sync-spec --check` (CI gate mode)**: verifies all 4 input SHA-256 digests against `vendor/SHA256SUMS`, regenerates all 4 outputs in memory, and fails without modifying disk if any output differs or is missing.
- **`check-stacks`**: runs Python unit tests first, then for each selected board builds (unless `--no-build`) with `-Z emit-stack-sizes` and runs `tools/check_stack.py` (with `--require-stack-sizes` when using the `target/stack-check` ELF).
- **`kani`**: runs `cargo kani --output-format terse -j <N>` across the selected verified crates (`--all`, `--fast`, or `--crate`), parses per-harness timings and summary counts, prints the workspace timing table, and fails on any harness error or (with `--check-budgets`) any timing-budget violation.

## Invariants, Evidence & Gaps

| Invariant | Enforcement | Evidence |
| --- | --- | --- |
| Generated outputs cannot silently drift from pinned upstream inputs or checksums | `check_input_hashes` + `write_or_check_artifact(check = true)` | [tests/check_drift.py](tests/check_drift.py), [../../scripts/quality-gate.sh](../../scripts/quality-gate.sh#L48) |
| Protocol header macros respect wire widths and unambiguous Pipe response flags | Bounds checks and doc-comment parser in `protocol_header::parse` | [src/protocol_header.rs](src/protocol_header.rs#L197-L227) |
| Struct header rejects unsupported expressions, shift overflows, conditional protocol values, and malformed `@packet`/`@repeatable` annotations | Strict expression/directive/doc parsers in `protocol_structs::parse` | [src/protocol_structs.rs](src/protocol_structs.rs#L582-L714) |
| Enum variant naming stays stable when shorter members are added and handles numeric/keyword identifiers | `emit_protocol_enum`, `rust_variant_name`, `screaming_snake_case` | [src/main.rs](src/main.rs#L486-L523) |
| `config.yaml` and `opendisplay_structs.h` must agree on every packet's ID, `required`, `repeatable`, and `max_instances` | Cross-validation in `tlv::generate` | [src/tlv.rs](src/tlv.rs#L753-L812) |
| Workspace Kani gate detects failed harnesses, 0-harness crates, and synthetic per-harness (`> 30 s`) / total-suite (`> 180 s`) budget violations while honoring the 4 documented `pipe_receiver` exceptions | `kani::parse_args`, `kani::TerseParser`, `kani::check_budgets` | [src/kani.rs](src/kani.rs) unit tests |

### Known Gaps & Follow-Ups
- **No unit tests in `src/drive_presets.rs`**: `drive_presets::generate`, duplicate-name disambiguation, and `decode_hex` error handling rely solely on [tests/check_drift.py](tests/check_drift.py) against the live `drive-presets.json`.
- **No Rust tests for `check_stacks`**: board filter parsing and command assembly in `src/main.rs` are not unit-tested in Rust (ELF analysis itself is tested by `tools/test_check_stack.py`).
- **Checksum check is `--check`-only**: `cargo xtask sync-spec` without `--check` does not run `check_input_hashes`, and `write_or_check_artifact` writes in place via `fs::write` rather than temp-file + atomic rename.
- **No Kani proofs**: host code-generation/build tool; correctness of generated `od-proto` codecs is proved in `od-proto`'s Kani harnesses using the generated `symbolic()` constructors.
