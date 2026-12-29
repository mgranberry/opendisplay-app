# `od-specgen` Architecture

**Single source of truth** — [The manifest](spec-files.txt) identifies authoritative inputs and output paths. Rebuild generated files with `cargo xtask sync-spec` and detect stale copies with `cargo xtask sync-spec --check`.

Follows the [repository architecture and ownership registry rule](../../AGENTS.md#architecture-and-ownership-registry) and [crate AGENTS.md](AGENTS.md).

`od-specgen` (`tools/od-specgen`) is the workspace `xtask` binary (aliased as `cargo xtask` in [../../.cargo/config.toml](../../.cargo/config.toml)). It owns four host build/verification workflows:
1. `cargo xtask sync-spec [--check]` — deterministic code generation from pinned upstream OpenDisplay C headers, TLV YAML schema, and drive-presets JSON into `od-proto`, `od-device`, and `specs/`.
2. `cargo xtask check-stacks [--board nrf52|xiao-nrf52|xteink-x4] [--crate <pkg>]... [--target <triple>] [--top <N>] [--filter <substr>] [--max-frame <bytes>] [--no-build]` — orchestration of embedded board ELF builds and workspace crate `.rlib` builds (`-Z emit-stack-sizes`) plus LLVM stack-headroom and top-frame audits via [../check_stack.py](../check_stack.py).
3. `cargo xtask kani [--all | --fast] [--crate <name>]... [-j <N>] [--check-budgets]` — workspace-wide Kani proof runner across all 9 verified crates with per-crate timing summaries and budget enforcement (`OD-176`).
4. `cargo xtask quint [--typecheck | --verify | --replay | --all] [--spec <name>]...` — dynamic Quint model typechecking, TLC verification (`--backend=tlc`), and `od-host` ITF trace replay orchestration across all `specs/*.qnt` (excluding `generated_constants.qnt`) and `crates/od-host/tests/*quint_itf_replay.rs`.

## Ownership Registry

| Responsibility / Resource | Authoritative Owner | State Owned | Writers | Callers / Readers / External Effects |
| --- | --- | --- | --- | --- |
| CLI dispatch, path manifest & checksum verification | [src/main.rs](src/main.rs) (`run`, `generate`, `spec_paths`, `check_input_hashes`, `write_or_check_artifact`), [spec-files.txt](spec-files.txt) | Stateless; embeds `spec-files.txt` at compile time | Writes 6 generated files when `check == false`; read-only when `--check` | Enforces `vendor/SHA256SUMS` on pinned upstream inputs in `--check` mode, rejects duplicate constants/strings across headers, diffs/writes generated artifacts; called by developers and [../../scripts/quality-gate.sh](../../scripts/quality-gate.sh) |
| Structured C header lexer & recursive-descent parser | [src/c_parser.rs](src/c_parser.rs) (`parse_header`, `tokenize`, `eval_c_expr_str`, `extract_doc_tag`, `CPrimitive`, `CStruct`, `CEnum`, `CDefine`) | Stateless | None | Zero-dependency C lexer + recursive-descent parser extracting `#define` macros, `enum`s, packed `struct`s with exact byte offsets, `OD_STATIC_ASSERT(sizeof(struct ...) == N)` size verification, and Doxygen `@doc` comments; rejects conditional declarations outside the top-level include guard and overflowing shifts |
| Protocol header parser (`opendisplay_protocol.h`) | [src/protocol_header.rs](src/protocol_header.rs) (`Constants`, `parse`, `pipe_response_flags`) | Stateless | None | Uses `c_parser` to parse `#define` numeric/string macros, enforces wire-width bounds (`CMD_*` ≤ `u16::MAX`, `AUTH_STATUS_*`/`OD_ERR_PIPE_*`/`RESP_*` ≤ `u8::MAX`), and derives `PIPE_RESP_FLAG_*` from `CMD_PIPE_WRITE_START` doc comments |
| Shared structs header parser (`opendisplay_structs.h`) | [src/protocol_structs.rs](src/protocol_structs.rs) (`Constants`, `PacketSpec`, `ProtocolEnum`, `WireStruct`, `WireField`, `parse`, `parse_packet_specs`) | Stateless | None | Uses `c_parser` to extract `enum`s + doc comments, `OD_*` macros, `@packet`/`@required`/`@repeatable max=N` metadata, and all packed `struct` definitions with endianness, field offsets, and `@enum`/`@reserved` tags |
| Wire structs emitter (`opendisplay_structs.h`) | [src/wire_structs.rs](src/wire_structs.rs) (`generate`) | Stateless | Emits `crates/od-proto/src/generated/wire_structs.rs` | Emits zero-alloc `#![no_std]` framing (`@packet outer|single|single-ex`) and message (`@message CMD_*`) structs with `WIRE_LEN`, field offset constants, `const fn decode`/`encode`, `decode_slice`/`encode_into`, doc comments, and typed enum accessors |
| Wire constants & Quint emitter | [src/main.rs](src/main.rs#L84-L242) (`generate`, `emit_protocol_enum`, `common_prefix`, `rust_variant_name`, `screaming_snake_case`) | Stateless | Emits `crates/od-proto/src/generated/wire_constants.rs` and `specs/generated_constants.qnt` | Produces SHA-256 header digests, `CommandOpcode`/`PipeNackCode`/`AuthStatus` newtypes, constants, and `#[repr(u32)]` enums (`from_wire`, `TryFrom<u32>`) for `od-proto` and Quint specs |
| TLV schema codegen (`config.yaml` × `opendisplay_structs.h`) | [src/tlv.rs](src/tlv.rs#L6-L751) (`generate`, `emit_validate_reserved`, `emit_getter`, `emit_setter`, `upper_camel_case`) | Stateless | Emits `crates/od-proto/src/generated/tlv_schema.rs` | Enforces schema version `1.6`, cross-checks `@packet`/`@required`/`@repeatable`/`max_instances` between header and YAML, and emits fixed `Packet<B>` + `Ref`/`Mut` views, extended zero-copy `Packet<'a>` types, `legacy_body_len`, `PACKET_MULTIPLICITY`, `validate_known_packet_body`, `CONFIG_FIELDS`, and `#[cfg(kani)]` `symbolic` constructors |
| Drive presets codegen (`drive-presets.json`) | [src/drive_presets.rs](src/drive_presets.rs#L5-L143) (`generate`, `sanitize_const_name`, `decode_hex`) | Stateless | Emits `crates/od-device/src/generated/drive_presets.rs` | Parses panel metadata and hex packet bodies into `DrivePreset`, `DrivePresetPacket`, per-panel constants, and `ALL_PRESETS` for `od-device` |
| Approved Rodie private wire extensions codegen (`rodie_extensions.yaml`) | [src/rodie_extensions.rs](src/rodie_extensions.rs) (`generate`) | Stateless | Emits `crates/od-proto/src/generated/rodie_extensions.rs` | Enforces private opcode (`0x00A0..=0x00AF`) and FlexTLV (`0xF0..=0xFE`) range bounds and rejects any collision with upstream `wire_constants` or `tlv_schema` |
| Embedded board & crate `.rlib` stack-headroom orchestration (`check-stacks`) | [src/main.rs](src/main.rs) (`BOARD_STACK_SPECS`, `BoardStackSpec`, `CheckStacksArgs`, `parse_check_stacks_args`, `check_stacks`, `run_checked`) | Stateless subprocess orchestrator | Spawns `python3` and `cargo` builds into `<board>/target/stack-check` or `target/stack-check` | Runs [../test_check_stack.py](../test_check_stack.py), then either builds/audits workspace crate `.rlib`s (`--crate <pkg>` with `--top` / `--filter` / `--max-frame`) or builds selected boards (`nrf52`, `xiao-nrf52`, `xteink-x4`) with `-Z emit-stack-sizes` (clearing `CARGO`/`RUSTC`/`RUSTUP_TOOLCHAIN` so per-board `rust-toolchain.toml` applies) and invokes [../check_stack.py](../check_stack.py) |
| Workspace Kani proof runner & budget gate (`kani`) | [src/kani.rs](src/kani.rs) (`VERIFIED_CRATES`, `FAST_CRATES`, `DOCUMENTED_HARNESS_EXCEPTIONS`, `PER_HARNESS_BUDGET_SECS`, `TOTAL_VERIFY_BUDGET_SECS`, `parse_args`, `check_budgets`, `run`) | Stateless subprocess orchestrator & terse-output parser | Spawns `cargo kani -p <crate> --output-format terse -j <N>` | Verifies all 9 Kani-bearing crates (`od-proto`, `od-crypto-rust`, `od-device`, `od-device-net`, `od-device-ble`, `od-ota`, `od-imaging`, `od-host`, `od-bridge`), prints per-crate pass counts and wall-clock verify durations (excluding compile), and enforces `< 30 s` per-harness (outside the 4 documented `pipe_receiver` exceptions) and `< 240 s` (4 min) total verify budgets under `--check-budgets`; called by [../../scripts/quality-gate.sh](../../scripts/quality-gate.sh) and `.github/workflows/ci.yml` |
| Quint model verification & ITF replay runner (`quint`) | [src/quint.rs](src/quint.rs) (`QUINT_PKG`, `EXCLUDED_SPEC_FILE`, `QuintMode`, `QuintRunner`, `parse_args`, `discover_specs`, `discover_replay_tests`, `select_specs`, `select_replay_tests`, `build_typecheck_command`, `build_verify_command`, `build_replay_command`, `run`) | Stateless subprocess orchestrator | Spawns `quint` (or `npx --yes --package @informalsystems/quint@0.35.0 quint`) and `cargo test -p od-host --test <name> --locked` | Dynamically discovers standalone `specs/*.qnt` (excluding `generated_constants.qnt`) and `crates/od-host/tests/*quint_itf_replay.rs`, runs `typecheck`, `verify --backend=tlc`, and strict ITF trace replay (`OD_REQUIRE_QUINT=1`, `OD23_REQUIRE_QUINT=1`, `OD102_REQUIRE_QUINT=1`), and prints per-step timing summaries |

## Cross-Crate Generated Contracts ([spec-files.txt](spec-files.txt))

| Pinned Upstream Input | Generated Output | Primary Consumers |
| --- | --- | --- |
| `upstream/opendisplay-protocol/src/opendisplay_protocol.h` + `opendisplay_structs.h` | `crates/od-proto/src/generated/wire_constants.rs` | `od-proto`, `od-imaging`, `od-device`, board/host crates |
| `upstream/opendisplay-protocol/src/opendisplay_structs.h` | `crates/od-proto/src/generated/wire_structs.rs` | `od-proto`, `od-device`, `od-host` |
| `upstream/opendisplay-protocol/src/opendisplay_protocol.h` + `opendisplay_structs.h` | `specs/generated_constants.qnt` | Quint formal protocol models |
| `upstream/opendisplay.org/httpdocs/firmware/toolbox/config.yaml` + `opendisplay_structs.h` | `crates/od-proto/src/generated/tlv_schema.rs` | `od-proto::config`, `od-imaging::profile`, firmware/host config tools |
| `upstream/opendisplay.org/httpdocs/firmware/toolbox/drive-presets.json` | `crates/od-device/src/generated/drive_presets.rs` | `od-device` panel preset lookup |
| `specs/rodie_extensions.yaml` | `crates/od-proto/src/generated/rodie_extensions.rs` | `od-proto`, `od-ota`, `od-device-ble`, `od-device-net`, `od-host` |

## Architecture Diagram

```mermaid
flowchart LR
    Manifest["spec-files.txt + vendor/SHA256SUMS"]
    ProtoH["opendisplay_protocol.h"]
    StructsH["opendisplay_structs.h"]
    ConfigYaml["config.yaml (v1.6)"]
    PresetsJson["drive-presets.json"]
    ExtYaml["specs/rodie_extensions.yaml"]

    Main["src/main.rs (sync-spec / check-stacks / kani / quint)"]
    HdrParser["src/protocol_header.rs"]
    StrParser["src/protocol_structs.rs"]
    TlvGen["src/tlv.rs"]
    PresetGen["src/drive_presets.rs"]
    ExtGen["src/rodie_extensions.rs"]
    KaniRunner["src/kani.rs"]
    QuintRunner["src/quint.rs"]

    WireRs["od-proto/src/generated/wire_constants.rs"]
    TlvRs["od-proto/src/generated/tlv_schema.rs"]
    QuintOut["specs/generated_constants.qnt"]
    PresetsRs["od-device/src/generated/drive_presets.rs"]
    ExtRs["od-proto/src/generated/rodie_extensions.rs"]
    StackPy["tools/check_stack.py + board ELFs"]
    KaniCrates["9 verified workspace crates (cargo kani)"]
    QuintTargets["specs/*.qnt + od-host *quint_itf_replay.rs"]

    Manifest --> Main
    ProtoH --> HdrParser
    StructsH --> StrParser
    HdrParser --> Main
    StrParser --> Main
    StrParser -->|"PacketSpec map"| TlvGen
    ConfigYaml --> TlvGen
    PresetsJson --> PresetGen
    ExtYaml --> ExtGen
    Main -->|"upstream opcodes + TLV IDs"| ExtGen

    Main --> WireRs
    Main --> QuintOut
    TlvGen --> TlvRs
    PresetGen --> PresetsRs
    ExtGen --> ExtRs
    Main -->|"check-stacks"| StackPy
    Main --> KaniRunner
    KaniRunner -->|"--output-format terse -j N"| KaniCrates
    Main --> QuintRunner
    QuintRunner -->|"typecheck / verify --backend=tlc / cargo test"| QuintTargets
```

## Lifecycle & Modes

`od-specgen` is a short-lived, stateless CLI process:
- **`sync-spec` (write mode)**: parses all 5 inputs and writes all 5 outputs via `fs::write`.
- **`sync-spec --check` (CI gate mode)**: verifies the 4 upstream input SHA-256 digests against `vendor/SHA256SUMS`, regenerates all 5 outputs in memory, and fails without modifying disk if any output differs or is missing.
- **`check-stacks`**: runs Python unit tests first, then either audits workspace crate `.rlib`/bin top frames (`--crate <pkg>` with `-Z emit-stack-sizes` into `target/stack-check` and `tools/check_stack.py --top <N>`) or builds/audits each selected board ELF (with `--require-stack-sizes` when using the `target/stack-check` ELF, plus optional `--top <N>` frame ranking).
- **`kani`**: runs `cargo kani --output-format terse -j <N>` across the selected verified crates (`--all`, `--fast`, or `--crate`), parses per-harness timings and summary counts, prints the workspace timing table, and fails on any harness error or (with `--check-budgets`) any timing-budget violation.
- **`quint`**: dynamically discovers `specs/*.qnt` (excluding `generated_constants.qnt`) and `crates/od-host/tests/*quint_itf_replay.rs`, filters by any `--spec <name>` flags, runs the requested phase(s) (`--typecheck`, `--verify`, `--replay`, or `--all` by default) via local `quint` or pinned `npx @informalsystems/quint@0.35.0` and `cargo test -p od-host --test <name> --locked` with strict Quint env flags, and prints a per-step timing summary.

## Invariants, Evidence & Gaps

| Invariant | Enforcement | Evidence |
| --- | --- | --- |
| Generated outputs cannot silently drift from pinned upstream inputs or checksums | `check_input_hashes` + `write_or_check_artifact(check = true)` | [tests/check_drift.py](tests/check_drift.py), [../../scripts/quality-gate.sh](../../scripts/quality-gate.sh#L48) |
| Protocol header macros respect wire widths and unambiguous Pipe response flags | Bounds checks and doc-comment parser in `protocol_header::parse` | [src/protocol_header.rs](src/protocol_header.rs#L197-L227) |
| Struct header rejects unsupported expressions, shift overflows, conditional protocol values, and malformed `@packet`/`@repeatable` annotations | Strict expression/directive/doc parsers in `protocol_structs::parse` | [src/protocol_structs.rs](src/protocol_structs.rs#L582-L714) |
| Enum variant naming stays stable when shorter members are added and handles numeric/keyword identifiers | `emit_protocol_enum`, `rust_variant_name`, `screaming_snake_case` | [src/main.rs](src/main.rs#L486-L523) |
| `config.yaml` and `opendisplay_structs.h` must agree on every packet's ID, `required`, `repeatable`, and `max_instances` | Cross-validation in `tlv::generate` | [src/tlv.rs](src/tlv.rs#L753-L812) |
| Approved private wire extensions stay within `0x00A0..=0x00AF` / `0xF0..=0xFE` and never collide with upstream opcodes or TLVs | Range + collision checks in `rodie_extensions::generate` | `rejects_out_of_range_and_colliding_private_extensions` in [src/rodie_extensions.rs](src/rodie_extensions.rs) |
| Workspace Kani gate detects failed harnesses, 0-harness crates, and synthetic per-harness (`> 30 s`) / total-suite (`> 240 s`) budget violations while honoring the 4 documented `pipe_receiver` exceptions | `kani::parse_args`, `kani::TerseParser`, `kani::check_budgets` | [src/kani.rs](src/kani.rs) unit tests |

| `check-stacks` CLI parsing rejects conflicting `--board` + `--crate` flags and parses `--top`/`--filter`/`--max-frame` | `parse_check_stacks_args` | `check_stacks_arg_parser_handles_boards_crates_top_and_conflicts` in [src/main.rs](src/main.rs) + [../test_check_stack.py](../test_check_stack.py) |
| `quint` CLI parsing rejects conflicting mode flags, excludes `generated_constants.qnt`, dynamically discovers specs & `*quint_itf_replay.rs` tests, and constructs exact `quint`/`npx`/`cargo test` commands | `quint::parse_args`, `quint::discover_specs`, `quint::discover_replay_tests`, `quint::select_specs`, `quint::select_replay_tests`, `quint::build_*_command` | [src/quint.rs](src/quint.rs) unit tests |

### Known Gaps & Follow-Ups
- **No unit tests in `src/drive_presets.rs`**: `drive_presets::generate`, duplicate-name disambiguation, and `decode_hex` error handling rely solely on [tests/check_drift.py](tests/check_drift.py) against the live `drive-presets.json`.
- **Checksum check is `--check`-only**: `cargo xtask sync-spec` without `--check` does not run `check_input_hashes`, and `write_or_check_artifact` writes in place via `fs::write` rather than temp-file + atomic rename.
- **No Kani proofs**: host code-generation/build tool; correctness of generated `od-proto` codecs is proved in `od-proto`'s Kani harnesses using the generated `symbolic()` constructors.
