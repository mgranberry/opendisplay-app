import 'dart:async';

import 'package:flutter/foundation.dart';

import '../ble/universal_ble_adapter.dart';
import '../mock/studio_mocks.dart';
import 'mirror_rules.dart';
import 'mirror_source_renderer.dart';
import 'notification_mirror_bridge.dart';
import 'widget_layout_composer.dart';

/// Canonical render/upload profile shared by Studio mirror previews,
/// foreground auto-mirror, and headless background mirror so initial frames
/// and refresh notifications are bit-for-bit identical.
abstract final class MirrorRenderProfile {
  static const String fitMode = 'contain';
  static const String algorithm = 'floyd_steinberg';
  static const bool autoContrast = false;
  static const double contrast = 1.0;
  static const int rotationDeg = 0;
  static const int fallbackWidth = 800;
  static const int fallbackHeight = 480;
}

/// Result of one [MirrorDispatcher.dispatchDue] pass.
@immutable
class MirrorDispatchReport {
  const MirrorDispatchReport({
    required this.sent,
    required this.failed,
    required this.skipped,
    this.nextPendingDelayMs,
  });

  final int sent;
  final int failed;
  final int skipped;

  /// Soonest remaining cooldown across any enabled rule target that was not
  /// yet due (or still has pending work), so callers always reschedule it.
  final int? nextPendingDelayMs;

  String get status => (failed > 0 && sent == 0) ? 'error' : 'ok';
  String get summary => 'sent=$sent failed=$failed skipped=$skipped';
}

/// Returns the more restrictive of [a] and [b] (`icon` > `sender` > `full`).
MirrorPrivacyFilter mostRestrictivePrivacy(
  MirrorPrivacyFilter a,
  MirrorPrivacyFilter b,
) {
  int rank(MirrorPrivacyFilter f) => switch (f) {
    MirrorPrivacyFilter.icon => 2,
    MirrorPrivacyFilter.sender => 1,
    MirrorPrivacyFilter.full => 0,
  };
  return rank(a) >= rank(b) ? a : b;
}

/// Single Source of Truth (SSOT) for rendering, content-gating, debouncing,
/// and uploading auto-mirror rules to one or more e-paper tags.
///
/// Used identically by both:
/// - Foreground `MainActivity` (auto-timer, push updates, and `Run Now`)
/// - Headless `MirrorBackgroundService` (`backgroundMirrorEntrypoint()`)
///
/// Never mutates Studio's interactive image intake state.
class MirrorDispatcher {
  MirrorDispatcher({
    required this.ble,
    required this.ruleStore,
    required this.layoutStore,
    required this.getCapturedNotifications,
    required this.getNotificationAssets,
    required this.captureWidgetSnapshot,
    this.captureThemedWidgetSnapshot,
    this.globalPrivacyFilter = MirrorPrivacyFilter.full,
    this.notificationsEnabled = true,
    this.widgetsEnabled = true,
    this.getLivePolicy,
  });

  final BleBridgeController ble;
  final MirrorRuleStore ruleStore;
  final WidgetLayoutStore layoutStore;
  final Future<List<CapturedNotification>> Function() getCapturedNotifications;
  final Future<NotificationAssets?> Function(String key) getNotificationAssets;
  final Future<Uint8List?> Function({
    required int appWidgetId,
    required int width,
    required int height,
    required double scaleFactor,
    required double targetDensity,
  })
  captureWidgetSnapshot;
  final ThemedWidgetSnapshotCapturer? captureThemedWidgetSnapshot;
  final MirrorPrivacyFilter globalPrivacyFilter;
  final bool notificationsEnabled;
  final bool widgetsEnabled;
  final FutureOr<MirrorPolicy> Function()? getLivePolicy;

  Future<MirrorPolicy> _loadLivePolicy() async {
    const failClosed = MirrorPolicy(
      notificationsEnabled: false,
      widgetsEnabled: false,
      privacyFilter: MirrorPrivacyFilter.icon,
    );
    if (ruleStore.isFailedClosed) {
      return failClosed;
    }
    if (!ruleStore.isLoaded) {
      await ruleStore.load();
      if (ruleStore.isFailedClosed || !ruleStore.usesRustEngine) {
        return failClosed;
      }
    }
    if (getLivePolicy != null) {
      final uiPolicy = await getLivePolicy!();
      if (!ruleStore.usesRustEngine || ruleStore.isFailedClosed) {
        return failClosed;
      }
      final committed = ruleStore.currentPolicy;
      return MirrorPolicy(
        notificationsEnabled:
            uiPolicy.notificationsEnabled && committed.notificationsEnabled,
        widgetsEnabled: uiPolicy.widgetsEnabled && committed.widgetsEnabled,
        privacyFilter: mostRestrictivePrivacy(
          uiPolicy.privacyFilter,
          committed.privacyFilter,
        ),
        generation: committed.generation,
      );
    }
    final persisted = await ruleStore.loadPolicy();
    return MirrorPolicy(
      notificationsEnabled:
          notificationsEnabled && persisted.notificationsEnabled,
      widgetsEnabled: widgetsEnabled && persisted.widgetsEnabled,
      privacyFilter: mostRestrictivePrivacy(
        globalPrivacyFilter,
        persisted.privacyFilter,
      ),
      generation: persisted.generation,
    );
  }

  /// Dispatches all due (or all enabled when [force] is true) rules grouped by
  /// device: pick a device, run its pending mirror updates, disconnect cleanly
  /// (handled per session), then pick the next device.
  ///
  /// Never mutates `ble.selectedTag` or Studio's image intake state.
  Future<MirrorDispatchReport> dispatchDue({
    bool force = false,
    String trigger = 'auto_mirror',
    bool Function()? shouldContinue,
  }) async {
    if (!ruleStore.isLoaded) {
      await ruleStore.load();
    }
    final nowMs = DateTime.now().millisecondsSinceEpoch;
    var sent = 0;
    var failed = 0;
    var skipped = 0;
    var invalidFrameDeferred = false;

    // Group work by target device so we process one device at a time.
    // When Rust's single-writer engine is active, delegate eligibility and
    // cooldowns to Rust's `claimAttempt` (SSOT, `OD-161` item 4) instead of
    // duplicating scheduling decisions in Dart.
    final byDevice = <String, List<MirrorRule>>{};
    for (final rule in ruleStore.rules) {
      if (!rule.enabled || rule.targetDeviceKeys.isEmpty) continue;
      final targets = (force || ruleStore.usesRustEngine)
          ? rule.targetDeviceKeys
          : rule.dueTargets(nowMs);
      for (final targetKey in targets) {
        (byDevice[targetKey] ??= []).add(rule);
      }
      // Mark cooling sibling targets pending only in non-Rust fallback mode.
      if (!force && !ruleStore.usesRustEngine && targets.isNotEmpty) {
        final coolingSiblings = rule.targetDeviceKeys
            .where(
              (k) =>
                  !targets.contains(k) &&
                  rule.remainingCooldownMs(k, nowMs) > 0,
            )
            .toList(growable: false);
        if (coolingSiblings.isNotEmpty) {
          await ruleStore.markPending(rule.id, coolingSiblings);
        }
      }
    }

    if (byDevice.isEmpty) {
      return MirrorDispatchReport(
        sent: 0,
        failed: 0,
        skipped: 0,
        nextPendingDelayMs: _computeSoonestCooldownDelay(
          DateTime.now().millisecondsSinceEpoch,
        ),
      );
    }

    // Track the soonest typed deferral deadline reported by Rust claim admission.
    int? deferredWakeAtMs;

    Future<void> runDevice(
      String targetKey,
      List<MirrorRule> rulesForDevice,
    ) async {
      if (shouldContinue != null && !shouldContinue()) return;
      if (ble.isUploadingDevice(targetKey)) return;

      final targetTag = ble.visibleTags
          .where((t) => t.deviceKey == targetKey)
          .firstOrNull;
      if (targetTag == null) {
        skipped += rulesForDevice.length;
        return;
      }

      for (final rule in rulesForDevice) {
        if (shouldContinue != null && !shouldContinue()) break;
        if (ble.isUploadingDevice(targetKey)) break;
        int? capturedRevision;
        MirrorAttemptClaim? activeClaim;
        Future<void> resolveNoSend(
          String ruleId,
          MirrorAttemptClaim? claim,
        ) async {
          if (claim != null) {
            await ruleStore.completeClaimUnchanged(claim.attemptId);
          } else {
            await ruleStore.clearPending(
              ruleId,
              targetKey,
              expectedRevision: capturedRevision,
            );
          }
        }

        try {
          // Refresh live policy/snapshot first so [liveRule] reflects the
          // freshest committed state across multi-rule and headless passes.
          final policyAtStart = await _loadLivePolicy();
          final liveRule = ruleStore.ruleForId(rule.id);
          if (liveRule == null ||
              !liveRule.enabled ||
              !liveRule.targetDeviceKeys.contains(targetKey)) {
            skipped++;
            continue;
          }
          capturedRevision = liveRule.revision;
          if (liveRule.kind == MirrorRuleKind.notification &&
              !policyAtStart.notificationsEnabled) {
            skipped++;
            continue;
          }
          if ((liveRule.kind == MirrorRuleKind.widget ||
                  liveRule.kind == MirrorRuleKind.layout) &&
              !policyAtStart.widgetsEnabled) {
            skipped++;
            continue;
          }
          if (ruleStore.usesRustEngine) {
            // Acquire the atomic claim BEFORE capturing notifications or layout
            // inputs so the claim's source_seq and board_json are never newer
            // than the rendered pixels (`OD-145` #2/#4).
            final outcome = await ruleStore.claimAttempt(
              liveRule.id,
              targetKey,
              force: force,
              expectedCheckpointVersion:
                  liveRule.checkpointVersionByTarget[targetKey] ?? 0,
            );
            if (outcome.claim == null) {
              if (outcome.deferredUntilMs != null) {
                final d = outcome.deferredUntilMs!;
                if (deferredWakeAtMs == null || d < deferredWakeAtMs!) {
                  deferredWakeAtMs = d;
                }
              }
              skipped++;
              continue;
            }
            activeClaim = outcome.claim;
          }

          // Snapshot live notifications AFTER claim admission so any event
          // recorded before the claim is visible here, and any event recorded
          // after the claim bumps source_seq and survives completion.
          final List<CapturedNotification> capturedNotifs;
          if ((liveRule.kind == MirrorRuleKind.notification ||
                  liveRule.kind == MirrorRuleKind.layout) &&
              policyAtStart.notificationsEnabled) {
            try {
              capturedNotifs = await getCapturedNotifications();
            } on NotificationSnapshotUnavailableException {
              debugPrint(
                '[mirror] rule=${liveRule.id} target=$targetKey deferred: notification snapshot unavailable',
              );
              if (activeClaim != null) {
                await ruleStore.completeClaimDeferred(
                  activeClaim.attemptId,
                  retryDelayMs: 5000,
                );
                activeClaim = null;
              }
              invalidFrameDeferred = true;
              skipped++;
              continue;
            }
          } else {
            capturedNotifs = const <CapturedNotification>[];
          }

          final cfg = ble.cachedConfigFor(targetKey);
          final width = (cfg != null && cfg.panelWidth > 0)
              ? cfg.panelWidth
              : MirrorRenderProfile.fallbackWidth;
          final height = (cfg != null && cfg.panelHeight > 0)
              ? cfg.panelHeight
              : MirrorRenderProfile.fallbackHeight;
          final colorSchemeWire = cfg?.colorSchemeWire ?? 0;
          final metrics = DisplayMetricsSpec(
            panelWidth: width,
            panelHeight: height,
            activeWidthMm: cfg?.activeWidthMm ?? 0,
            activeHeightMm: cfg?.activeHeightMm ?? 0,
            screenDiagonalTenthsInch: cfg?.screenDiagonalTenthsInch ?? 0,
          );
          final effectivePrivacy = mostRestrictivePrivacy(
            policyAtStart.privacyFilter,
            liveRule.privacyFilter,
          );

          final SourceRenderOutcome renderOutcome;
          var effectiveRotationDeg = MirrorRenderProfile.rotationDeg;
          var expectedFrameWidth = width;
          var expectedFrameHeight = height;
          if (liveRule.kind == MirrorRuleKind.notification &&
              policyAtStart.notificationsEnabled) {
            renderOutcome = await renderNotificationRuleSource(
              rule: liveRule,
              capturedNotifs: capturedNotifs,
              effectivePrivacy: effectivePrivacy,
              width: width,
              height: height,
              getNotificationAssets: getNotificationAssets,
            );
          } else if (liveRule.kind == MirrorRuleKind.widget &&
              policyAtStart.widgetsEnabled) {
            renderOutcome = await renderWidgetRuleSource(
              rule: liveRule,
              width: width,
              height: height,
              targetDensity: metrics.effectiveDensity,
              captureWidgetSnapshot: captureWidgetSnapshot,
            );
          } else if (liveRule.kind == MirrorRuleKind.layout &&
              policyAtStart.widgetsEnabled) {
            // Render strictly from the immutable board snapshot bound to the
            // active Rust claim (never a stale cached board from layoutStore).
            final board = activeClaim != null
                ? (activeClaim.boardJson != null
                      ? WidgetLayoutBoard.fromJson(activeClaim.boardJson!)
                      : null)
                : layoutStore.boardForId(liveRule.sourceId);
            effectiveRotationDeg =
                board?.rotationDeg ?? MirrorRenderProfile.rotationDeg;
            final canvasDims =
                board?.canvasDimensions(width, height) ??
                (width: width, height: height);
            expectedFrameWidth = canvasDims.width;
            expectedFrameHeight = canvasDims.height;
            renderOutcome = await renderLayoutRuleSource(
              board: board,
              policyAtStart: policyAtStart,
              capturedNotifs: capturedNotifs,
              width: canvasDims.width,
              height: canvasDims.height,
              targetDensity: metrics.effectiveDensity,
              combinePrivacy: mostRestrictivePrivacy,
              getNotificationAssets: getNotificationAssets,
              captureWidgetSnapshot: captureWidgetSnapshot,
              captureThemedWidgetSnapshot: captureThemedWidgetSnapshot,
            );
          } else {
            renderOutcome = const SourceRenderUnchanged(
              reason: 'source disabled by policy',
            );
          }

          final Uint8List png;
          final bool layoutIncludedNotifications;
          switch (renderOutcome) {
            case SourceRenderReady(
              png: final renderedPng,
              :final includedNotifications,
            ):
              png = renderedPng;
              layoutIncludedNotifications =
                  liveRule.kind == MirrorRuleKind.layout &&
                  includedNotifications;
            case SourceRenderUnchanged():
              skipped++;
              final c = activeClaim;
              activeClaim = null;
              await resolveNoSend(liveRule.id, c);
              continue;
            case SourceRenderExhausted(:final reason):
              debugPrint(
                '[mirror] rule=${liveRule.id} target=$targetKey skipped: $reason',
              );
              final c = activeClaim;
              activeClaim = null;
              await resolveNoSend(liveRule.id, c);
              skipped++;
              continue;
            case SourceRenderTemporarilyUnavailable(
              :final reason,
              :final retryDelayMs,
            ):
              debugPrint(
                '[mirror] rule=${liveRule.id} target=$targetKey deferred: $reason',
              );
              if (activeClaim != null) {
                await ruleStore.completeClaimDeferred(
                  activeClaim.attemptId,
                  retryDelayMs: retryDelayMs,
                );
                activeClaim = null;
              }
              invalidFrameDeferred = true;
              skipped++;
              continue;
          }

          final effectiveRefreshMode = liveRule.effectiveRefreshModeFor(
            targetKey,
          );
          final renderTag =
              '${colorSchemeWire}_${liveRule.algorithm}_${effectivePrivacy.name}_${liveRule.autoContrast}';
          final inspection = await inspectRenderedMirrorFrame(
            png,
            tag: renderTag,
            watchRegion: liveRule.watchRegion,
            expectedWidth: liveRule.kind == MirrorRuleKind.widget
                ? null
                : expectedFrameWidth,
            expectedHeight: liveRule.kind == MirrorRuleKind.widget
                ? null
                : expectedFrameHeight,
            requireOpaqueBackground: liveRule.kind != MirrorRuleKind.widget,
          );
          if (!inspection.isValid) {
            // Immediate containment for blank/transparent raster readback failures:
            // reject before signature comparison, heartbeat, or upload, preserve
            // last good checkpoint, and persist a bounded 5 s retry floor.
            debugPrint(
              '[mirror] rule=${liveRule.id} target=$targetKey rejected invalid frame: '
              'reason=${inspection.invalidReason} dims=${inspection.width}x${inspection.height} '
              'alphaZero=${inspection.alphaZeroCount} nonWhite=${inspection.nonWhiteCount} '
              'sig=${inspection.signature}',
            );
            if (activeClaim != null) {
              await ruleStore.completeClaimDeferred(
                activeClaim.attemptId,
                retryDelayMs: 5000,
              );
              activeClaim = null;
            }
            invalidFrameDeferred = true;
            skipped++;
            continue;
          }
          final contentKey = inspection.signature;
          final heartbeatDue = activeClaim != null
              ? activeClaim.heartbeatDue
              : liveRule.isHeartbeatDue(targetKey, nowMs);
          if (!force &&
              !heartbeatDue &&
              !liveRule.hasNewContentFor(targetKey, contentKey)) {
            debugPrint(
              '[mirror] rule=${liveRule.id} target=$targetKey skipped: unchanged',
            );
            final c = activeClaim;
            activeClaim = null;
            await resolveNoSend(liveRule.id, c);
            skipped++;
            continue;
          }

          // Re-verify live persisted policy, layout notification permissions,
          // atomic Rust claim (rule + board + policy + checkpoint generations),
          // and cancellation immediately before transmission.
          if (shouldContinue != null && !shouldContinue()) break;
          if (ble.isUploadingDevice(targetKey)) break;
          if (activeClaim != null &&
              !await ruleStore.validateClaim(activeClaim.attemptId)) {
            await ruleStore.releaseClaim(activeClaim.attemptId);
            activeClaim = null;
            skipped++;
            continue;
          }
          final policyBeforeSend = await _loadLivePolicy();
          if (getLivePolicy == null) {
            await ruleStore.load();
          }
          final freshRule = ruleStore.ruleForId(liveRule.id);
          if (freshRule == null ||
              !freshRule.enabled ||
              freshRule.revision != capturedRevision ||
              !freshRule.targetDeviceKeys.contains(targetKey)) {
            if (activeClaim != null) {
              await ruleStore.releaseClaim(activeClaim.attemptId);
              activeClaim = null;
            }
            skipped++;
            continue;
          }
          if (freshRule.kind == MirrorRuleKind.notification &&
              !policyBeforeSend.notificationsEnabled) {
            if (activeClaim != null) {
              await ruleStore.releaseClaim(activeClaim.attemptId);
              activeClaim = null;
            }
            skipped++;
            continue;
          }
          if ((freshRule.kind == MirrorRuleKind.widget ||
                  freshRule.kind == MirrorRuleKind.layout) &&
              !policyBeforeSend.widgetsEnabled) {
            if (activeClaim != null) {
              await ruleStore.releaseClaim(activeClaim.attemptId);
              activeClaim = null;
            }
            skipped++;
            continue;
          }
          if (layoutIncludedNotifications &&
              (!policyBeforeSend.notificationsEnabled ||
                  policyBeforeSend.privacyFilter !=
                      policyAtStart.privacyFilter)) {
            if (activeClaim != null) {
              await ruleStore.releaseClaim(activeClaim.attemptId);
              activeClaim = null;
            }
            skipped++;
            continue;
          }
          if (mostRestrictivePrivacy(
                policyBeforeSend.privacyFilter,
                freshRule.privacyFilter,
              ) !=
              effectivePrivacy) {
            if (activeClaim != null) {
              await ruleStore.releaseClaim(activeClaim.attemptId);
              activeClaim = null;
            }
            skipped++;
            continue;
          }

          final matchingMode = cfg?.driveModes
              .where((m) => m.supported && m.name == effectiveRefreshMode)
              .firstOrNull;

          final report = await ble.sendTestPattern(
            deviceKeyOverride: targetKey,
            refreshMode: effectiveRefreshMode,
            algorithm: freshRule.algorithm,
            colorSchemeWire: colorSchemeWire,
            driveMode: matchingMode?.modeIndex,
            encodedImage: png,
            rotationDeg: effectiveRotationDeg,
            fitMode: MirrorRenderProfile.fitMode,
            contrast: MirrorRenderProfile.contrast,
            autoContrast: freshRule.autoContrast,
            trigger: trigger,
          );
          final outcome = report?.outcome ?? 'error';
          final ok =
              report != null &&
              outcome == 'completed' &&
              report.deviceKey == targetKey;
          debugPrint(
            '[mirror] rule=${freshRule.id} target=$targetKey mode=$effectiveRefreshMode '
            'trigger=$trigger outcome=$outcome'
            '${report?.error != null ? " err=${report!.error}" : ""}',
          );
          if (ok) {
            if (activeClaim != null) {
              final persisted = await ruleStore.completeClaimSent(
                activeClaim.attemptId,
                contentKey: contentKey,
                usedFullRefresh: effectiveRefreshMode == 'full',
              );
              activeClaim = null;
              if (persisted) {
                sent++;
              } else {
                debugPrint(
                  '[mirror] rule=${freshRule.id} target=$targetKey warning: upload succeeded but completeClaimSent did not persist',
                );
                failed++;
              }
            } else {
              sent++;
              await ruleStore.recordSent(
                freshRule.id,
                targetKey,
                DateTime.now().millisecondsSinceEpoch,
                contentKey: contentKey,
                usedFullRefresh: effectiveRefreshMode == 'full',
                expectedRevision: capturedRevision,
              );
            }
          } else if (outcome == 'busy' || outcome == 'cancelled') {
            // Contention or explicit cancellation — never record failure backoff.
            if (activeClaim != null) {
              await ruleStore.releaseClaim(activeClaim.attemptId);
              activeClaim = null;
            }
            skipped++;
            break;
          } else {
            failed++;
            if (activeClaim != null) {
              await ruleStore.completeClaimFailed(activeClaim.attemptId);
              activeClaim = null;
            } else {
              await ruleStore.recordFailed(
                freshRule.id,
                targetKey,
                DateTime.now().millisecondsSinceEpoch,
                expectedRevision: capturedRevision,
              );
            }
            // Device is likely out of range or unreachable; skip remaining
            // rules for this target in the current pass and move to next tag.
            break;
          }
        } catch (err) {
          failed++;
          if (activeClaim != null) {
            await ruleStore.completeClaimFailed(activeClaim.attemptId);
            activeClaim = null;
          } else {
            await ruleStore.recordFailed(
              rule.id,
              targetKey,
              DateTime.now().millisecondsSinceEpoch,
              expectedRevision: capturedRevision,
            );
          }
          debugPrint('[mirror] rule=${rule.id} target=$targetKey error=$err');
          break;
        } finally {
          if (activeClaim != null) {
            await ruleStore.releaseClaim(activeClaim.attemptId);
          }
        }
      }
    }

    // Fan out across distinct target devices concurrently (bounded to 3
    // simultaneous BLE sessions) so reachable tags update in parallel and an
    // out-of-range tag's 15 s timeout never delays other devices.
    const maxConcurrentDevices = 3;
    final entries = byDevice.entries.toList(growable: false);
    for (var i = 0; i < entries.length; i += maxConcurrentDevices) {
      final batch = entries.skip(i).take(maxConcurrentDevices);
      await Future.wait([
        for (final entry in batch) runDevice(entry.key, entry.value),
      ]);
    }

    final finishMs = DateTime.now().millisecondsSinceEpoch;
    var nextDelay = _computeSoonestCooldownDelay(finishMs);
    if (deferredWakeAtMs != null) {
      final rem = deferredWakeAtMs! - finishMs;
      final d = rem > 0 ? rem : 1000;
      if (nextDelay == null || d < nextDelay) {
        nextDelay = d;
      }
    }
    if (invalidFrameDeferred && (nextDelay == null || nextDelay > 5000)) {
      nextDelay = 5000;
    }
    return MirrorDispatchReport(
      sent: sent,
      failed: failed,
      skipped: skipped,
      nextPendingDelayMs: nextDelay,
    );
  }

  int? _computeSoonestCooldownDelay(int nowMs) {
    if (ruleStore.usesRustEngine) {
      final wakeAt = ruleStore.nextGlobalWakeAtMs;
      if (wakeAt == null) return null;
      final rem = wakeAt - nowMs;
      return rem > 0 ? rem : 1000;
    }
    int? soonest;
    void consider(int ms) {
      if (ms <= 0) return;
      if (soonest == null || ms < soonest!) soonest = ms;
    }

    for (final rule in ruleStore.rules) {
      if (!rule.enabled) continue;
      for (final key in rule.targetDeviceKeys) {
        final backoff = rule.remainingBackoffMs(key, nowMs);
        if (rule.pendingTargets.contains(key)) {
          final rem = rule.remainingCooldownMs(key, nowMs);
          consider(rem > backoff ? rem : backoff);
        } else if (backoff > 0) {
          consider(backoff);
        }
        final hb = rule.remainingHeartbeatMs(key, nowMs);
        if (hb != null && hb > 0) {
          consider(hb > backoff ? hb : backoff);
        }
      }
    }
    return soonest;
  }
}
