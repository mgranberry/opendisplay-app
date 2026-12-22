# OD-177 · Nordic BLE bond persistence

Reviewed the working tree on od-100-render-shadow-now, starting at a3dc584 with unrelated edits in progress. Scope includes the shared BLE boundary, both Nordic boards, and the X4 caller affected by the trait change. No hardware writes.

## Ownership and findings

**B1 · High · Resolved.** The former Nordic SharedBlePersistence inherited a missing record and a successful no-op save. The combined binary used that wrapper even on the BLE-only fallback path. [ConfigPersistence](../crates/od-device-ble/src/persistence.rs) now requires both methods in bonding builds. In an isolated copy I removed both implementations from SharedConfigPersistence. The compiler rejected the mutant with E0046 naming both methods. The explicit no-storage implementation reports failure on save.

**B2 · High · Resolved in revision.** A power check at pairing time could go stale before a queued write. In a temporary test using the production shared adapter, hold the persistence mutex, poll persist_pairing_bond once, revoke write permission, release the lock and poll again. The first draft returned Ready(Ok(())). I reran the same sequence against the revision and observed Busy with zero erases. The shared adapter checks after acquiring persistence. [NrfFlashRegion](../devices/od-nrf/src/lib.rs) awaits SharedFlash and samples the board callback again before submitting erase. The lower-lock host test uses a simulated flash implementation. Actual radio timeslot scheduling remains hardware-only.

**B3 · Medium · Resolved in revision.** The first draft copied runtime hook signatures and defaults into two traits. BleRuntimeHooks now owns that interface once. ConfigPersistence extends it with storage operations. Both [Nordic](../devices/nrf52/src/app.rs) and [X4](../devices/xteink-x4/src/app.rs) concurrent paths use SharedConfigPersistence. Board hooks supply telemetry and power policy. The shared adapter serializes access, and each board retains its own storage scheme.

## Evidence and limits

- Both [Nordic](../devices/nrf52/memory.x) and [XIAO](../devices/xiao-nrf52/memory.x) reserve the bond sector at 0xE7000 after three 4096-byte config sectors at 0xE4000. The [ODBN codec](../crates/od-device-ble/src/bond.rs) still owns the 48-byte format. A read now awaits flash availability. An actual read error still maps to no usable bond.
- [Adapter tests](../crates/od-device-ble/tests/bond_persistence.rs) exercise the production mutex adapter, codec, and stack insertion with a fake controller and simulated storage. Save A, reopen, restore, replace with B, reopen, and compare adjacent regions. Failure after single-sector erase can lose the previous bond. The implementation does not guarantee atomic replacement across power loss. Pairing can succeed in RAM even when persistence reports a failure locally.
- Before the change four [offline erase fixtures](../crates/od-device-ble/src/offline_erase.rs) failed with bonding and the host Embassy timer. The revised fixtures simulate a boot between config generations and retain the pre-health Busy rejection. No production rollback rule changed.
- Independent release checks used cargo check --offline --locked --release with BLE, Thread and both on each Nordic target, plus X4 default, no defaults and sleep-trial via its patched diagnostic workspace. These passed. An unpatched trial build lacks diagnostic symbols. X4 deliberately rejects mutually exclusive experiment features together.
- No new standalone state machine was introduced. The compile-fail mutation checks the trait boundary. Controlled poll order checks queuing and cancellation. Neither proves hardware progress. For silicon validation, pair while Thread is active, reboot, confirm reconnection without pairing, then repeat after replacement with a second peer. Verify retained configuration and Thread connectivity after each boot.

**B4 · Test correction · Resolved.** Dropping a pinned reference left the actual queued future alive until scope exit. The test now drops an owned pinned future while the competing lock is still held and verifies that the outer mutex is available immediately. The next save succeeds. This covers cancellation before erase begins.

## Verdict

Software review passes. Hardware verification remains open. Independent cargo test -p od-device-ble --offline --locked runs passed with no defaults (19), bonding (34), and all features (34), counting overlapping tests separately by configuration. Strict all-target, all-feature Clippy for od-device-ble and the tools/deicide scan passed. cargo xtask check-stacks reported estimated remaining headroom of 155.1 KiB on nRF52, 74.7 KiB on XIAO and 16.2 KiB on X4. Estimates exclude deeper callees and ISRs. No Kani harness for the bond codec was added or run.
