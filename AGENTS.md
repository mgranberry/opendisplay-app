# Anti-Apotheosis covenant

- God classes are banned. A name like "Coordinator" or "Manager" is a review prompt that responsibilities are poorly separated. Give each state transition **one authoritative owner** with narrow inputs and private mutation surfaces; expose events and read-only results to collaborators; keep composition roots free of duplicated policy.
- Test every sibling adapter against the same observable contract. When a completion can arrive late or out of order, prove how the owner correlates it to the active attempt (`TxId`, generation token). Build bounded Kani proofs on narrow production owners — small responsibilities are easy to read and verify.

## Architecture and ownership registry

Every first-party Rust crate (including standalone firmware and tools) must have a crate-root `AGENTS.md` linking this rule and an `ARCHITECTURE.md`. Create both with new crates, read `ARCHITECTURE.md` before editing, and update it in the same change whenever responsibilities, module boundaries, state transitions, persistence, dependencies, or cross-crate contracts change (update both ends).

- **Ownership registry:** One row per responsibility or independently mutable resource naming module, symbol, source link, owned state, sole writers, and callers/readers/external effects. Flag stateless helpers, delegated ownership, and shared policy vs. adapter mechanics explicitly.
- **Single source of truth (SSOT):** Identify where each rule, protocol decision, persisted value, derived view, cache, and generated artifact originates, when it invalidates, and how stale writes are fenced. Route sibling transports through one policy owner; keep independent test oracles separate.
- **Mermaid diagram & lifecycles:** Directed graph of real owners, calls/events, and external boundaries, plus state diagrams/transition tables for init, legal transitions, persistence, failure, cancellation, stale completions, and reset/release.
- **Invariants & honest gaps:** Map each invariant to types, visibility, doctests, tests, or Kani harnesses. Resolve duplicate decision owners or document the specific conflict and follow-up; empty templates and planned designs never count.

# Backwards compatibility

- Maintain wire-format backwards compatibility. Before a public `0.5` release, internal Rust/Dart API backwards compatibility is NOT a goal — delete superseded wrappers and fields in the cutover commit.

# Readability & anti-pyramid Rust craft

- **KISS & DRY via SSOT:** Keep designs as simple as the mission allows, never simpler. Search with `rg` before adding protocol, framing, CRC, or schema-offset helpers so every algorithm lives in one place.
- **Vertical protocol-action layout:** Organize protocol/state-machine modules top-down by action or phase (`validate -> plan -> apply -> emit`) with cohesive submodules instead of 2,000+ line grab-bag files. Keep inline `#[cfg(test)]` / `#[cfg(kani)]` suites in dedicated sibling files (`tests.rs`, `kani_proofs.rs`) once a module passes ~500 lines.
- **Flatten control flow (`<= 3` nesting levels, `<= 60–80` LOC handlers):** Use `let ... else` guard clauses and early returns at the top of handlers to reject invalid states, auth failures, and bounds errors immediately. Never build 4–6 level `if`/`match` pyramids.
- **Narrow borrows & effect sinks over `&mut self` god-borrows:** Pass only the sub-owner slices/fields a transition needs and emit typed `Effect` values into a sink/batch instead of threading `&mut self` through 500-line async functions.
- **Tell-Don't-Ask & Pit-of-Success Boundaries:** Replace boolean flag soup (`is_x`, `has_y`, `pending_z`) with explicit sum-type FSM enums and exhaustive `match (state, event)` tables (zero `_ =>` wildcards on protocol/FSM enums). Encapsulate state invariants behind domain methods rather than letting callers inspect fields and mutate externally. **Banned:** (a) passing `trusted`/`authenticated`/`verified`/`skip_*` `bool`s across policy or store boundaries (mint a private-field witness token at the single verification boundary + `compile_fail` doctest), (b) adding an optional `*_with_policy` side-method while keeping an unchecked primary default (change the primary entry point so the compiler forces every caller to update), (c) carrying raw wire `flags: u8` past decode. Use clean strategy traits/seams where transports or backends vary.
- **Explicit wire parsing & atomic encoders:** Use protocol terms and generated constants — zero magic numbers or multi-meaning positional tuples in production code. Parse via checked wire cursors with explicit byte order. For incremental encoders, preflight full capacity (including trailing CRCs) with checked arithmetic before mutating builder state or output bytes; test one-byte-short, exact-capacity, and overflow cases.
- **Generated code:** Keep generated Rust readable (`tools/od-specgen`); emit named offsets/masks, regenerate via `cargo xtask sync-spec`, and verify with `cargo xtask sync-spec --check`.
- **Allocation-free core:** Preserve the zero-alloc, dependency-free `#![no_std]` `od-proto` core.

# Task history & wire extensions

- Treat Git history as a durable task record: include task ID/title, state, change summary, verification commands/outcomes, review, and remaining caveats (only evidence actually obtained).
- Record genuine upstream OpenDisplay protocol defects/ambiguities (with reproducible wire evidence) in `~/SyncThing/SyncThinged/Personal/OpenDisplayApp/OpenDisplay Protocol Issues.md` — never project-local bugs.
- **Never invent or modify private wire extensions without user approval:** never add/change Rodie-private opcodes (`0x00A0..=0x00AF`), private FlexTLVs (`0xF0..=0xFE`), or custom framing without discussing first. Approved extensions live in [`specs/rodie_extensions.yaml`](specs/rodie_extensions.yaml), generate into `crates/od-proto/src/generated/rodie_extensions.rs` via `cargo xtask sync-spec`, update [`docs/specs/protocol-extensions.md`](docs/specs/protocol-extensions.md) in the same change, and pass `cargo xtask sync-spec --check` + `tools/deicide` (`OD-EXT-WIRE`).

# Proofs

- **Prove shared production transitions:** Give shared auth, ownership, and lifecycle FSMs one deterministic owner with injectable time/persistence/transport outcomes. Prove base case, inductive steps, cancellation, expiry, and stale completions against production code with Kani (and Loom/interleaving tests for concurrent atomics).
- **Budgets:** Keep every individual Kani proof `< 30 s` and the full suite `< 4 min` (at `-j4`, excluding compile). Documented `-j4` exceptions in `od-proto::pipe_receiver::kani_proofs`: `proof_pipe_receiver_sr_hole_fill_drains_k2_empty_tail` (`32.42 s`), `..._k2_preserved_tail` (`35.89 s`), `..._ooo_buffer_and_dup_preservation` (`38.56 s`), `..._k1` (`44.16 s`). Run focused harnesses with `--output-format terse` (or `--output-into-files`); use `-j1` when swarming (max `-j2` solo) to avoid CBMC OOM spikes.
- **Fast, non-vacuous harnesses:**
  - Specialize decoder/slice lengths with `const` generics (keeping subsets, orders, and bytes symbolic), prefer `assert!(a == b)` over `assert_eq!`, and use a universal symbolic `witness` index instead of full-buffer loops.
  - Avoid `.unwrap()`/`.unwrap_err()` (drags `core::fmt::Debug` into CBMC) and avoid symbolic muxing over large engine enums — use `let Ok(v) = res else { panic!("...") };` and concrete-variant inductive harnesses.
  - Mark one-shot permits/obligations (`PublishToken`, `EffectBatch`, `RetirementPermit`, `RebootObligation`, `PreparationTicket`, `StagedSack`, `OwnerLease`, `OtaSlotLease`, `FlashWriteTx`, `PanelPowerGate`, `DormantPeripheral`) `#[must_use]` + `!Clone`/`!Copy` with private constructors and **both** `compile_fail` and compiling twin doctests. Close Rust's affine-drop hole (`*slot = None` silently dropping a live lease/obligation) with **zero MCU release cost**: store active leases in a private `LeaseSlot<L>` banning bare `= None`, gate timed sessions/bursts on an `ArmedTimerGuard` minted only when the backstop timer is armed, and add a `#[cfg(any(test, debug_assertions, kani))] impl Drop` **linear drop-bomb** (`assert!(self.disarmed)`) disarmed exclusively inside the explicit `commit`/`abort`/`reap`/`park`/`release` method (with negative drop-bomb test/Kani coverage). Separate distinct integer domains (`PinNumber`, `SectorIdx`, `SessionId`, `TransferGen`) via `#[repr(transparent)]` newtypes.
  - Assert wire opcodes, offsets, and masks against independent pinned literals (never production constants), add `kani::cover!` on every boundary/rejection arm (100% satisfied), use explicit `while` loops over iterators in Kani-checked helpers, and verify at least one reverted broken-mutant kill per changed decision.

# Embedded devices & resource constraints

- Pack bits, use the smallest integer types, and avoid floats without explicit confirmation.
- Put shared device logic in `od-device` rather than arch/board crates. When touching feature-gated or shared board APIs, build `--no-default-features`, default, and optional features (e.g., `--features sleep-trial`).
- **Shared stateful scratch ownership:** Command handlers that can early-NACK must verify shared resources (`DeviceCore::inflater`, `session_scratch`) are not owned by an active transfer before mutating/resetting.
- **Rollback-preserving pre-reboot hooks:** Never reclaim `inactive_sector()` before a new untrusted config/OTA boots and survives its healthy window; await explicit `GattConnectionEvent::Disconnected` before blocking flash work.
- **Single monomorphization & stack discipline:** Never instantiate large generic async servers (`run_with_device_and_ota`, `serve_client`, `on_request_with_async_sink`) with multiple sink types or inline closures; unify behind one wrapper/helper. Keep large buffers (`>= 128 B`) in `StaticCell` (`&mut` borrows, never moved into `join(...)` futures) and **avoid missed-NRVO double stack copies**: never build a large local array and move it into `Ok(Self { buf })`, never reset/assign large structs (`>= 256 B`) via `*self = Self::new(...)` or `self.state = Enum::Large(Big::new())` (mutate/init in place instead), and keep read-only runtime LUTs in `static` `.rodata` (unless required by `const fn`). Check headroom with `cargo xtask check-stacks`.
- **RAII leases & peripheral dormancy:** Gate cross-transport shared resources behind `#[must_use]` RAII leases (`ExclusiveOwner`/`OwnerLease`, `OtaSlotLease`). Wrap static/long-lived HAL peripherals whose `Drop` performs low-power teardown (`Qspi`, `Spim`, `Saadc`, `Tsens`, `Twim`, `Uarte`) in `DormantPeripheral` or `PanelPowerGate` (or construct-and-drop per use) and record verified idle register states (`ENABLE=0`, `PSEL=0xFFFFFFFF`, `DPMEN=1`, errata) in `ARCHITECTURE.md`.

# Testing, task hygiene & security

- **Exact assertions & real entry points:** Assert exact reply bytes/variants and resulting state transitions (never just `is_ok()` or `assert_ne!(old_err)`). Pair unit tests with integration tests through real dispatchers (`serve_tcp_connection`, `dispatch_frame`, `UdpSession`, `serve_client`) and verify Flutter features are reachable from `app/lib/main.dart` over real `od-bridge` FFI (`app/AGENTS.md`).
- **Negative & boundary coverage:** Test genuinely invalid inputs and distinct error variants (`AuthRequired`, `IntegrityFailure`, `Nack`, `Timeout`, EOF), plus exact-limit, +1 overflow, partial-read timeout, and disconnect/reconnect cleanup. Keep new test suites in focused files.
- **Task hygiene:** Read the full task description and references before coding; fix classes of bugs across all sibling paths; never weaken negative tests or proofs; run every edited Kani harness and report timings; suggest rule improvements on wrap-up.
- **Android & FFI teardown:** After editing Android startup, channels, or storage, verify `am force-stop` + `am start -W` cold launch with empty `adb logcat -b crash -d`. Keep native engine-fencing owners registered until the last deferred FFI lease teardown completes.
- **Security:** Never write custom cryptography — use established off-the-shelf providers.
