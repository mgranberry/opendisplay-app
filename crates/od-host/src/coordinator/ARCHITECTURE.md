# Host Session Multiplexer Architecture (`coordinator`)

The `coordinator` module implements `od-host`'s portable, deterministic session multiplexer for OpenDisplay devices. It arbitrates concurrent callers, multiple transports per physical tag (BLE GATT, LAN TCP, WebBluetooth/WebSocket), multi-step compound operations, authentication, and persistent recovery state without depending on a specific async runtime or OS clock.

## Overview & Mental Model

The multiplexer is split into two layers:

1. **Synchronous, poll-driven core (`Coordinator<S>`)**:
   - Pure state machine driven by caller actions (`submit_job`, `cancel_job`, `resume_compound_step`, `ingest_discovery_at`) and unified deterministic turns (`step_turn`, which wraps the `pub(crate)` `handle_event` and `poll` reducers, plus `poll_timers`).
   - Emits explicit `CoordinatorEffect` commands (`Connect`, `Transmit`, `StartAuth`, `BeginOrderedDrain`, `RetireReceivePath`, `Disconnect`, `CancelConnect`, `JobTerminal`) rather than performing I/O directly.
   - Enforces a **timer-first deadline tie policy**: `now_ms >= deadline` is expired, and `step_turn(now_ms, Some(...), ...)` / `resume_compound_step(now_ms, ...)` evaluate expired timers before processing late events.

2. **Thin async adapters (`LocalCoordinatorDriver` & `NativeCoordinatorDriver`)**:
   - `LocalCoordinatorDriver<S, A, C>` (`!Send`, `Rc<RefCell<_>>`) targets single-threaded WASM runtimes.
   - `NativeCoordinatorDriver<S, A, C>` (`Send + Sync`, `Arc<Mutex<_>>`) targets multi-threaded native runtimes (desktop, mobile, Flutter FFI).
   - Both delegate to a single `AdapterCore<S, A, C>` parameterized over a `Clock` (`SharedFakeClock` for deterministic tests/WASM, `SystemClock` for native wall-clock), ensuring dropping an active `JobHandle` cancels the job with an accurate timestamp and queues teardown effects without holding locks across wakers.

## Module Map

| File | Responsibility |
| :--- | :--- |
| `mod.rs` | `Coordinator<S>` struct, constructors, capability/metadata queries & setters (`seed_verified_etag`, `seed_cached_snapshot`, `update_device_max_payload`), progress/result lookup, `snapshot`, and `next_deadline`. |
| `submit.rs` | Job admission validation (`validate_submit_request`), `submit_job`, `resume_compound_step`, `cancel_job`, and `dequeue_next_job` with `EffectBatch` sinks. |
| `link_events.rs` | Deterministic polling (`poll`, `poll_timers`, `poll_timers_internal`), queue sweeps, `advance_device`, `ensure_eligible_connection`, `ensure_auth`, and `apply_auth_outcome`. |
| `step_exec.rs` | Protocol step startup (`start_current_step`), driver polling (`poll_active_driver`), Pipe->Direct fallback (`perform_direct_fallback`), and completed-step state/advancement (`apply_completed_step_state`, `advance_completed_step`). |
| `recovery.rs` | Link retirement/terminalization (`retire_link_and_finish`, `finish_active_job`, `record_job_terminal`) and recovery-obligation persistence (`OD-203` `R16`). |
| `config_meta.rs` | Pure stateless FlexConfig metadata, drive-mode, calibration, grayscale-map, and physical-diagonal parsers (`parse_drive_mode_summaries`, `parse_calibration_summaries`, `parse_gray4_code_map`, `parse_config_device_metadata`; `OD-203` `R16`). |
| `types.rs` | Public IDs (`DeviceId`, `RouteId`, `JobId`, `DrainToken`, `CallerId`), `CoordinatorConfig`, `JobSpec`, `CompoundStep`, `CoordinatorEffect`, `CoordinatorEvent`, `TerminalOutcome`. |
| `ports.rs` | Portable traits & test doubles: `Clock` (`FakeClock`, `SharedFakeClock`, `SystemClock`), `Storage` (`MemoryStorage`, `RecoveryObligation`), and `Authenticator` (`FakeAuthenticator`). |
| `identity.rs` | `HardwareKey`, `IdentityRegistry` (1:1 hardware key ↔ `DeviceId`, `RouteKind` ↔ `DeviceId`), and MSD/READ_IDENT discovery payload parsing. |
| `discovery.rs` | `ingest_discovery_at`, provisional-to-canonical alias reconciliation, DHCP IP reassignment detachment, `MsdFlags::reboot_flag()` invalidation, and `clear_provisional_conflicts`. |
| `routing.rs` | `validate_admission`, `route_permitted`, and `select_eligible_route` (`Automatic` ranking: verified LAN > verified BLE > unverified LAN > unverified BLE). |
| `state.rs` | Per-device `DeviceState`, `ActiveJob`, `ActivePhase`, `LinkState`, `AuthSlot`, `InFlightWrite` (`WriteKind`), and `IdentityConflict`. |
| `retirement.rs` | Single legality table and retirement owner (`RetirementPermit`, `decide_exit_cleanup`, `decide_cleanup_completion`, `decide_disconnect`, `Coordinator::begin_job_retirement`) shared by `cancel_job`, `retire_link_and_finish`, `poll_timers_internal`, `complete_link_cleanup`, and `on_disconnected` (`OD-167`). |
| `step_plan.rs` | Single step-planning and fallback-preparation boundary (`OD-168`): `ValidatedBaseline`, `UploadRefreshIntent`, `ConfigReadPurpose`, typed completed-read results (`NormalConfigReadResult` / `VerifyConfigReadResult` / `ReconcileConfigReadResult`), move-only single-use `FallbackPermit`/`FallbackReceipt`, shared `prepare_config_read` / `prepare_upload_driver`, and `classify_completed_step_result`. |
| `turn.rs` | Single deterministic turn API (`Coordinator::step_turn`, `Coordinator::wake_plan`), non-`Clone` `#[must_use]` `EffectBatch`, exhaustive `WakePlan` (`Ready` / `WaitUntil` / `Parked`), and pure `classify_wake_plan` / `min_live_deadline` / `resolve_deadline_tie` helpers (`OD-166`). Used by all 5 production loops (`od-bridge` BLE/LAN probes, `od` CLI info/config, `DisplayDriver`) and `AdapterCore`. |
| `events.rs` | Pure `Copy` event-admission predicate (`admit_coordinator_event`, `DeviceEventGate`, `EventIdentity`, `EventAdmission`, `OD-164`) plus transport & auth event handlers (`on_connected`, `on_connect_failed`, `on_write_completed`, `on_notification`, `on_disconnected`, `on_ordered_drain_completed`, `on_receive_path_retired`, `on_auth_completed`). |
| `cache.rs` | Bounded FIFO `ResultCache` (count + TTL eviction, caller ownership) and `ProgressBroker` (coalescing latest-value subscriptions, `max_progress_subscriptions`). |
| `invariants.rs` | `Coordinator::debug_check_invariants` runtime oracle checking job/byte conservation, registry bijections, `hw_confirmed_routes`, and `ActivePhase` ↔ `LinkState` consistency. |
| `async_adapter.rs` | `AdapterCore`, `LocalCoordinatorDriver` / `LocalJobHandle` / `LocalProgressStream`, `NativeCoordinatorDriver` / `NativeJobHandle` / `NativeProgressStream`. |
| `driver/mod.rs` | `DriverStep`, `SessionBuffers` (`control_epoch: TransferGen` + bounded early-frame queue), `UploadDeadlines`, and shared wire helpers. |
| `driver/read.rs` | `ConfigReadDriver` (FlexTLV envelope parsing & `panel`/`drive_caps`/`transfer_caps` derivation) and `ReadIdentDriver`. |
| `driver/upload.rs` | `ImageUploadDriver` (unified host clock / early-notification / progress adapter over `od_proto::image_upload::ImageUpload` for Pipe, Direct, Partial1bpp, and FW 3.x `drive_mode`, tagging every transmit with a unique `WriteKind::UploadTx(UploadWriteToken)`). |

## Architectural Diagrams

### 1. Multiplexer Layering & Ownership

```mermaid
flowchart TD
    subgraph Callers["Async Runtime Callers"]
        Native["NativeCoordinatorDriver (Send + Sync: Flutter, Desktop, Android)"]
        Local["LocalCoordinatorDriver (!Send: WASM Web Studio)"]
    end

    subgraph AsyncLayer["Thin Async Adapter (async_adapter.rs)"]
        ACore["AdapterCore (JobSlot wakers, pending_effects cap, injected Clock)"]
    end

    subgraph SyncCore["Synchronous Poll-Driven Coordinator (coordinator/)"]
        subgraph Shared["Shared Services on Coordinator"]
            Reg["IdentityRegistry (HardwareKey and RouteKind maps)"]
            Store["Storage + Authenticator Ports (ETags, RecoveryRecords, Aliases)"]
            Cache["ResultCache (Caller + TTL + Count) and ProgressBroker"]
        end

        subgraph PerTag["Per-Device State (BTreeMap of DeviceId to DeviceState)"]
            Routes["Routes + hw_confirmed_routes + Conflict Barrier"]
            Queue["Bounded FIFO Queue (Job and Retained-Byte Caps)"]
            Active["Single ActiveJob Reservation (Compound Pipeline)"]
            Link["LinkState (Generation, AuthSlot, Tagged InFlightWrite)"]
            PState["PartialState + Recovery Barriers (Config / DisplayBaseline)"]
        end
    end

    subgraph Drivers["Protocol Step Drivers (driver/mod, read, write, upload)"]
        SBuf["SessionBuffers (control_epoch + Early-Frame Queue) + UploadDeadlines"]
        Proto["od-proto (no_std: Session, ConfigReader, ImageUpload)"]
    end

    subgraph Transports["Platform Transport Adapters (Events In / Effects Out)"]
        BLE["BLE GATT (OD-31 / OD-104)"]
        LAN["LAN mDNS + Framed TCP (OD-32)"]
        Web["WebBluetooth / WebBridge (OD-45)"]
    end

    Native --> ACore
    Local --> ACore
    ACore -->|"submit, cancel, resume_compound_step, step_turn"| Shared
    ACore --> PerTag
    Shared <--> PerTag
    Active --> SBuf
    SBuf --> Proto
    Link <-->|"CoordinatorEffect / CoordinatorEvent (Generation + WriteId + DrainToken)"| BLE
    Link <-->|"CoordinatorEffect / CoordinatorEvent"| LAN
    Link <-->|"CoordinatorEffect / CoordinatorEvent"| Web
```

### 2. Per-Device Link & Cleanup Lifecycle (Ordered Drain vs. Full Disconnect)

Retiring a cancelled or failed job on an ordered-drain transport (`supports_ordered_drain == true`) emits **only** `BeginOrderedDrain(DrainToken)`, keeping `(handle, generation)` open until `OrderedDrainCompleted` returns with the matching `DrainToken`. Switching routes (`TearingDownPriorLink`), non-drainable transports (BLE), or drain timeouts (`cleanup_timeout_ms`) perform full link teardown (`RetireReceivePath` + `Disconnect`).

```mermaid
stateDiagram-v2
    state "Disconnected (Idle or Queued)" as Disconnected
    state "Connecting (Generation G)" as Connecting
    state "Connected - Ready at Step Boundary" as Ready
    state "Connected - Authenticating (AuthRequestId)" as Authenticating
    state "Connected - RunningDriver (Read, Write, ImageUpload)" as RunningDriver
    state "Connected - AwaitingNextStep (Idle Deadline)" as AwaitingStep
    state "CleaningUp - Ordered Drain (Same Handle, Gen G, DrainToken)" as DrainingLive
    state "CleaningUp - Disconnecting Link (RetireReceivePath + Disconnect)" as Disconnecting

    [*] --> Disconnected
    Disconnected --> Connecting : "Dequeue Job emits Connect(G)"
    Connecting --> Ready : "Connected(H, G)"
    Connecting --> Disconnected : "ConnectFailed or Timeout emits CancelConnect(G)"

    Ready --> Authenticating : "Step requires auth emits StartAuth"
    Authenticating --> Ready : "AuthCompleted(Authenticated)"
    Authenticating --> Disconnecting : "Auth Denied or Timeout"

    Ready --> RunningDriver : "Start Step (MTU-checked frame)"
    RunningDriver --> Ready : "Step Completed (advance step_index)"
    Ready --> AwaitingStep : "AwaitNextStep"
    AwaitingStep --> Ready : "resume_compound_step (validates caller + expiry)"
    AwaitingStep --> Disconnecting : "ReservationIdle Timeout"

    RunningDriver --> DrainingLive : "begin_job_retirement emits BeginOrderedDrain(DrainToken) + holds RetirementPermit"
    DrainingLive --> Ready : "OrderedDrainCompleted(DrainToken) consumes RetirementPermit, clears AuthSlot, reuses H + G"
    DrainingLive --> Disconnecting : "cleanup_timeout_ms expired emits RetireReceivePath + Disconnect"

    RunningDriver --> Disconnecting : "begin_job_retirement (BLE / Error / Timeout) or TearingDownPriorLink (permit: None)"
    Disconnecting --> Disconnected : "complete_link_cleanup consumes RetirementPermit on Disconnected / ReceivePathRetired / Timeout"
```

### 3. Staged `PlannedReconnect` & Post-Reboot Identity Verification

When `PlannedReconnect` targets a new endpoint (`new_route: Some(kind)`), `verify_identity: true` is mandatory. The candidate route is held as a staged route (`staged_route_id`, `verified = false`): while staged, discovery (`ingest_discovery_at`) and `clear_provisional_conflicts` record `hw_confirmed_routes` evidence only and **never** promote `verified = true` or call `save_verified_alias`. Promotion + `save_verified_alias` happen in one place (`apply_completed_step_state`) **only** when both `hw_confirmed_routes` has independent `HardwareKey` confirmation **and** post-reboot `CMD_READ_IDENT` confirms target + panel compatibility.

```mermaid
sequenceDiagram
    participant Caller
    participant Coord as Coordinator
    participant Store as Registry and Storage
    participant OldLink as Route A (Pre-Reboot)
    participant NewLink as Route B (Staged Candidate)

    Caller->>Coord: Compound [Upload/OTA, PlannedReconnect(Route B, verify_identity = true), PostStep]
    Coord->>OldLink: Complete Pre-Reboot Step
    Note over Coord,Store: Stage Route B with staged_route_id and verified = false (discovery records hw_confirmed_routes only)
    Coord->>OldLink: Disconnect(H1, G1)
    OldLink-->>Coord: Disconnected(H1, G1)

    loop Until Connected or reboot_deadline
        Coord->>NewLink: Connect(Route B, G2)
        NewLink-->>Coord: ConnectFailed(Transient)
        Note over Coord: Arm retry_at backoff (reconnect_retry_backoff_ms)
    end

    NewLink-->>Coord: Connected(H2, G2)
    Coord->>NewLink: Plaintext CMD_READ_IDENT (recovery_timeout_ms)
    NewLink-->>Coord: READ_IDENT Reply (target, panel)

    alt panel is None, target/panel conflicts, or cancelled
        Coord->>Store: Detach staged Route B (zero alias save)
        Coord->>Store: Mark ValidateConfiguration recovery barrier
        Coord->>NewLink: RetireReceivePath + Disconnect(H2, G2)
    else Identity compatible, but Route B lacks hw_confirmed_routes
        Coord->>Store: PartialState invalidate(Reboot) and keep Route B provisional (verified = false)
        alt Remaining steps are mutating
            Coord->>Store: Fail IdentityMismatch and detach staged Route B
        else Remaining steps are read-only
            Coord->>NewLink: Continue read-only steps on provisional Route B
        end
    else Identity compatible AND Route B is in hw_confirmed_routes
        Coord->>Store: Promote Route B (verified = true) and save_verified_alias (once)
        Coord->>Store: PartialState invalidate(Reboot) and save_partial_state
        Coord->>NewLink: Continue (StartAuth if PostStep requires auth)
    end
```

### 4. Unified `ImageUploadDriver` Normal & Verified-Baseline Partial Flows (`OD-115` / `OD-168`)

Both standalone (`JobSpec::UploadImage`) and compound (`CompoundStep::UploadImage`) jobs resolve through `step_plan::plan_upload_attempt` -> `step_plan::prepare_upload_driver` into a single `ImageUploadDriver` over `od_proto::image_upload::ImageUpload`. Every transmitted upload frame is tagged with `WriteKind::UploadTx(UploadWriteToken)`; Pipe-to-Direct `0x0085` fallback consumes a move-only single-use `FallbackPermit` while preserving the original absolute inactivity deadline, and partial requests require a private `ValidatedBaseline` token extracted from `PartialState`.

```mermaid
sequenceDiagram
    participant Coord as Coordinator and step_plan
    participant Drv as ConfigReadDriver and ImageUploadDriver
    participant Proto as od-proto (ConfigReader and ImageUpload)
    participant Xport as BLE or LAN Transport

    Note over Coord,Xport: Normal Upload - [ReadConfig, UploadImage (Full)]
    Coord->>Drv: Step 0 - prepare_config_read (Normal)
    Drv->>Proto: Session start(CMD_CONFIG_READ)
    Drv->>Xport: Transmit(WriteId 1 [Control], CMD_CONFIG_READ)
    Xport-->>Coord: WriteCompleted(1) + Multi-Chunk FlexTLV Notifications
    Drv->>Proto: ConfigReader push produces FlexEnvelope
    Proto-->>Coord: Apply panel + DriveModeCapabilities + TransferCapabilities

    Coord->>Drv: Step 1 - plan_upload_attempt (Full) and start_from_plan
    Drv->>Proto: ImageUpload poll_tx reserves START (UploadWriteToken 1)
    Drv->>Xport: Transmit(WriteId 2 [UploadTx(1)], CMD_PIPE_WRITE_START or CMD_DIRECT_WRITE_START)
    Xport-->>Coord: WriteCompleted(2) + START ACK
    Drv->>Proto: Pipelined DATA up to max_in_flight_writes (UploadTx tokens)
    Drv->>Xport: Transmit(WriteId 3..N [UploadTx], DATA + END)
    Xport-->>Coord: WriteCompleted + SACK / END ACK + RefreshSuccess (0x0073)
    Proto-->>Coord: UploadCompletion updates PartialState with committed_etag

    Note over Coord,Xport: Partial Upload - Requires ValidatedBaseline from PartialState
    Coord->>Coord: ValidatedBaseline::from_partial_state (rejects missing or zero ETag with StaleEtag)
    Coord->>Drv: plan_upload_attempt (Partial with ValidatedBaseline) and start_from_plan
    Drv->>Proto: ImageUpload poll_tx encodes partial rect + verified baseline ETag
    Drv->>Xport: Transmit(WriteId N+1 [UploadTx], CMD_PIPE_WRITE_START or CMD_PARTIAL_WRITE_START)
    Xport-->>Coord: WriteCompleted + START ACK / NACK(EtagMismatch -> invalidate PartialState)
    Drv->>Xport: Transmit(DATA + END)
    Xport-->>Coord: RefreshSuccess advances PartialState displayed_etag
```

## Key Safety Invariants & Contracts

Discovery checks route ID capacity before publishing a new device or binding a new alias. A confirmed endpoint reassignment still retires the old binding if the new allocation fails. Existing routes and migrated route IDs remain usable at exhaustion.

- **Obligation-Scoped Recovery (`RecoveryObligation`)**:
  - `ValidateConfiguration` (`needs_config_reconciliation`): blocks all mutating jobs. Cleared **only** by `JobSpec::ReconcileState` completing with a validated non-empty FlexTLV config (`capabilities.is_some()`). `NoConfig` and non-empty configs lacking `DisplayConfig` reset cached `drive_caps` and `transfer_caps`, invalidate `PartialState`, and preserve all recovery barriers. `VerifyOrRecover` never clears recovery.
  - `ConfirmDisplayBaseline` (`needs_display_baseline`): set on uncertain upload commits; blocks partial updates (`want_partial: true`) until a confirmed full-frame `UploadImage` completes.
- **Request-Scoped Early Frames (`control_epoch`)**:
  - `SessionBuffers` (for control/config drivers) and `ImageUploadDriver::early_notifications` tag early notifications with `control_epoch`. When `ImageUpload` restarts uncompressed Direct after `CompressionRefused`, `ImageUpload::control_epoch()` increments and stale buffered frames from the compressed attempt are discarded so an earlier reply cannot authorize bare `START`.
  - Oversized early notifications (`frame.len() > reply.len()`) fail closed before allocating.
- **Caller Trust Boundary (`CallerId`)**:
  - `lookup_result`, `active_step_results`, `subscribe_progress`, `cancel_job`, and `resume_compound_step` enforce caller ownership across live, queued, and cached terminal states (`Unauthorized` / `Expired` / `AlreadyTerminal`).
- **Resource Bounds & Backpressure (`CoordinatorConfig`)**:
  - **Logical queue caps**: `max_queued_jobs_per_device`, `max_global_jobs`, `max_retained_bytes_per_device`, and `max_global_retained_bytes` bound logical input bytes (`UploadImageSpec::frame_bytes`, `VerifyOrRecover::label`, and `PlannedReconnect` route metadata strings) across active and queued jobs.
  - **Driver/cache working memory (distinct from logical queue caps)**: `SessionBuffers` (`tx`, `reply <= 512B`, bounded `early_frames`), `ConfigReader` staging (`8192B`), zlib compression scratch, and `ResultCache` (`max_completed_results` copies) live outside the logical queue byte budget and are bounded by `max_pending_early_notifications`, `max_completed_results`, `max_progress_subscriptions`, and `max_metadata_string_bytes`.
  - **Pending driver effects bound**. The async driver applies backpressure to submissions and discovery at `max_pending_driver_effects`. Drain effects and retry a deferred observation before routing more work. For a positive threshold T and job cap J, budget T − 1 queued effects plus up to four cleanup effects per admitted job (begin drain, retire, disconnect, terminal) and two for reassignment of an idle link. This allowance covers mandatory cleanup even when the driver stalls. The raw `with_coordinator` escape hatch is for trusted setup and diagnostics only and bypasses adapter admission.
- **Runtime Invariant Oracle (`invariants.rs`)**:
  - `debug_check_invariants` runs in debug builds after mutations to verify job/byte conservation, registry bijections, `hw_confirmed_routes` consistency, absence of ghost devices, and `ActivePhase` ↔ `LinkState` alignment.
