# OD-131 / OD-132 — Astra Independent Review Handoff

## Scope
Commits `8a38dd5` → `f3b9d8b` (plus the pending 1-line `_sendToSelectedTag()` return-value hotfix in `app/lib/main.dart`):
1. **Multi-target auto-mirror rules & coalesced push queue**:
   - `app/lib/src/android/mirror_rules.dart`
   - `app/lib/main.dart` (`_runDueAutoMirrorRules`, `_schedulePushMirrorFlush`, `_triggerBackgroundMirrorNow`, `_sendToSelectedTag`, live e-paper notification gallery)
2. **Headless screen-off background execution (invoking `libod_bridge.so`)**:
   - `app/android/app/src/main/kotlin/org/opendisplay/opendisplay_studio/MirrorJobScheduler.kt`
   - `app/android/app/src/main/kotlin/org/opendisplay/opendisplay_studio/MirrorJobService.kt`
   - `app/android/app/src/main/kotlin/org/opendisplay/opendisplay_studio/MirrorBackgroundService.kt`
   - `app/android/app/src/main/kotlin/org/opendisplay/opendisplay_studio/NotificationMirrorService.kt`
   - `app/android/app/src/main/kotlin/org/opendisplay/opendisplay_studio/MainActivity.kt`
   - `app/lib/src/android/background_mirror_runner.dart`
3. **Physically-scaled widget rendering & launcher-style layout composer**:
   - `app/android/app/src/main/kotlin/org/opendisplay/opendisplay_studio/AppWidgetMirrorHost.kt`
   - `app/lib/src/android/widget_layout_composer.dart`
   - `app/lib/src/widgets/widget_layout_editor.dart`

## Specific Bugs Just Observed Live on `192.168.88.210:36935`
1. **3.5-second infinite refresh loop (fixed in working tree)**:
   - `_sendToSelectedTag()` returned `true` only when `capturedImage != null`. Because `_intake.loadInMemoryImage(...)` cleared `_decodedBlePreview` before calling `_sendToSelectedTag()`, it returned `false` even when `report.outcome == 'completed'`.
   - Consequently `_mirrorRules.recordSent()` never ran, leaving `lastSentByTargetMs` stale and re-triggering on every tick.
   - Fix: return `completed = report != null && report.outcome == 'completed'` independently of `capturedImage`.
2. **Dexcom G7 spurious refreshes & coalescing**:
   - `com.dexcom.g7` posts two active notifications: `id=1` (`"Dexcom app is running"`, no `RemoteViews`) and `id=36` (real BG number + direction icon + trend graph `bigContentView`). Fixed with `CapturedNotification.selectBestForPackage()`.
   - Dexcom also bumps `sbn.postTime` on identical ongoing refreshes and posts at ~300 s intervals, which previously either dropped early updates (falling back to JobScheduler's 15–29 m periodic window) or bypassed `onlyOnUpdate` gating.
   - Switched to `mirrorVisualSignature()` (`48×30` 2-bit grayscale thumbnail diff with `minDiffCells = 5`) + exact-delay `JobInfo.setMinimumLatency(remainingMs)` coalescing + foreground `_coalesceTimer`.
3. **Process-global `od-bridge` sink hijacking**:
   - `crates/od-bridge/src/ble.rs` (`bridge_hub()`) holds a single process-global `command_sink` and `progress_sink`. Spawning `MirrorBackgroundService`'s headless `FlutterEngine` while `MainActivity` was alive overwrote those sinks and destroyed them on exit, breaking subsequent UI sends (e.g., to `OD-X4`).
   - Current mitigation: `MainActivity.isInForeground` defers headless runs while UI is foregrounded, and `BleBridgeController.rebindChannels()` runs on `AppLifecycleState.resumed`.
4. **First frame after reset on `OD-X4` (`16:63:93:f6:8f:a5`)**:
   - Current mitigation forces `refreshMode = 'full'` when `lastSentByTargetMs[targetKey] == null` and passes explicit `fitModeOverride: 'contain'`, `contrastOverride: 1.0`, and `driveMode: 0`.

## Questions for Astra to Audit
1. Are there **any remaining state-machine bugs** in the push/coalesce/debounce loop (`_onNotificationFeedChanged`, `_schedulePushMirrorFlush`, `_runDueAutoMirrorRules`, `MirrorJobScheduler.nextNotificationDelayMs`, `MirrorBackgroundService`) that could cause:
   - infinite/rapid loops (including when `lastContentKeyByTarget` holds a legacy hash vs `vsig:` signature, or when `pendingTargets` stays non-empty after a skipped unchanged frame),
   - dropped updates during cooldown,
   - concurrent foreground + background access to `od-bridge` / `universal_ble` when `MainActivity` is paused (screen off) vs destroyed?
2. Is `mirrorVisualSignature()` (`48×30` 2-bit grayscale, `minDiffCells = 5`) the right threshold for **Dexcom G7** (specifically detecting a single-digit BG reading change or arrow rotation while ignoring keepalive noise)?
3. Does `MainActivity.isInForeground` + `rebindChannels()` cleanly protect `bridge_hub()` in every Android lifecycle transition (screen off, notification shade, app switcher, process restart)? Should `MirrorBackgroundService` run in a separate process or keep a single shared Dart/Kotlin owner?
4. Is there any remaining bug causing **first frame after reset** on `OD-X4` (`16:63:93:f6:8f:a5`) to render differently (host params vs `devices/xteink-x4/` firmware)?
5. Check `AppWidgetMirrorHost.renderSnapshotBitmap()` density scaling and `WidgetLayoutEditorCard` drag/resize edge cases.
