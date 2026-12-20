import 'dart:async';

import 'package:flutter/services.dart';
import 'package:flutter/widgets.dart';

import '../ble/universal_ble_adapter.dart';
import '../mock/studio_mocks.dart';
import '../rust/frb_generated.dart';
import 'mirror_rules.dart';
import 'notification_mirror_bridge.dart';
import 'widget_layout_composer.dart';
import 'widget_mirror_bridge.dart';

const MethodChannel _bgChannel = MethodChannel(
  'org.opendisplay.studio/bg_mirror',
);

/// Headless Flutter entrypoint invoked by Android's `MirrorBackgroundService`
/// when a periodic `JobScheduler` tick or an incoming notification matches an
/// enabled auto-mirror rule while the app is closed / screen is off.
///
/// Reuses `libod_bridge.so`, `BleBridgeController` (BLE + LAN),
/// `NotificationMirrorService`, and `AppWidgetMirrorHost` without starting any
/// UI. Always invokes `finishRun` on exit so the foreground service releases
/// its wake lock promptly.
@pragma('vm:entry-point')
Future<void> runBackgroundMirror() async {
  WidgetsFlutterBinding.ensureInitialized();
  var sentCount = 0;
  var failCount = 0;
  var skippedCount = 0;
  String status = 'ok';
  String summary = 'No due rules';

  try {
    await RustLib.init();

    final ruleStore = MirrorRuleStore();
    final layoutStore = WidgetLayoutStore();
    final notifDriver = MethodChannelNotificationMirrorDriver();
    final widgetDriver = MethodChannelWidgetMirrorDriver();
    final ble = BleBridgeController(driver: UniversalBlePlatformDriver());

    try {
      await Future.wait([
        ruleStore.load(),
        layoutStore.load(),
        ble.loadRememberedDevices(),
      ]);
      await ble.bind();

      final nowMs = DateTime.now().millisecondsSinceEpoch;
      final duePairs = <({MirrorRule rule, String targetKey})>[];
      for (final rule in ruleStore.rules) {
        for (final targetKey in rule.dueTargets(nowMs)) {
          duePairs.add((rule: rule, targetKey: targetKey));
        }
      }
      debugPrint(
        '[bg_mirror] loaded ${ruleStore.rules.length} rule(s), '
        '${duePairs.length} due target(s), ${ble.visibleTags.length} tag(s)',
      );

      if (duePairs.isEmpty) {
        summary = 'No due targets';
        return;
      }

      final notifEnabled = await notifDriver.isAccessEnabled();
      final capturedNotifs = notifEnabled
          ? await notifDriver.getCapturedNotifications()
          : const <CapturedNotification>[];

      for (final pair in duePairs) {
        final rule = pair.rule;
        final targetKey = pair.targetKey;
        final targetTag = ble.visibleTags
            .where((t) => t.deviceKey == targetKey)
            .firstOrNull;
        if (targetTag == null) {
          skippedCount++;
          continue;
        }
        ble.selectTag(targetTag, autoProbe: false);
        final cfg = ble.cachedConfigFor(targetKey);
        final width = (cfg != null && cfg.panelWidth > 0) ? cfg.panelWidth : 800;
        final height =
            (cfg != null && cfg.panelHeight > 0) ? cfg.panelHeight : 480;
        final colorSchemeWire = cfg?.colorSchemeWire ?? 0;
        final metrics = DisplayMetricsSpec(
          panelWidth: width,
          panelHeight: height,
          activeWidthMm: cfg?.activeWidthMm ?? 0,
          activeHeightMm: cfg?.activeHeightMm ?? 0,
          screenDiagonalTenthsInch: cfg?.screenDiagonalTenthsInch ?? 0,
        );

        Uint8List? png;
        String? contentKey;
        if (rule.kind == MirrorRuleKind.notification) {
          final match = CapturedNotification.selectBestForPackage(
            capturedNotifs,
            rule.sourceId,
          );
          if (match == null) {
            debugPrint(
              '[bg_mirror] rule=${rule.id} skipped: no notification match',
            );
            skippedCount++;
            continue;
          }
          NotificationAssets? assets;
          if (rule.privacyFilter == MirrorPrivacyFilter.full &&
              (match.hasVisuals || match.hasLargeIcon)) {
            assets = await notifDriver.getNotificationAssets(match.key);
          }
          png = await renderNotificationCardPng(
            match,
            width: width,
            height: height,
            privacyFilter: rule.privacyFilter,
            assets: assets,
          );
          // Hash rendered pixels instead of sbn.postTime so identical ongoing
          // refreshes (e.g. Dexcom G7 touching id=36) never trigger a send.
          contentKey = mirrorContentHash(png);
          if (!rule.hasNewContentFor(targetKey, contentKey)) {
            debugPrint(
              '[bg_mirror] rule=${rule.id} target=$targetKey skipped: identical pixels ($contentKey)',
            );
            skippedCount++;
            continue;
          }
          debugPrint(
            '[bg_mirror] rule=${rule.id} picked key=${match.key} '
            'rv=${match.hasRemoteView}(${assets?.remoteViewPng?.length ?? 0}B) '
            'pic=${match.hasPicture}(${assets?.picturePng?.length ?? 0}B) '
            'hash=$contentKey mode=${rule.refreshMode}',
          );
        } else if (rule.kind == MirrorRuleKind.widget) {
          final appWidgetId = int.tryParse(rule.sourceId);
          if (appWidgetId == null) {
            skippedCount++;
            continue;
          }
          png = await widgetDriver.captureWidgetSnapshot(
            appWidgetId: appWidgetId,
            width: width,
            height: height,
            targetDensity: metrics.effectiveDensity,
          );
        } else if (rule.kind == MirrorRuleKind.layout) {
          final board = layoutStore.boardForId(rule.sourceId) ??
              layoutStore.defaultBoard;
          if (board.items.isEmpty) {
            skippedCount++;
            continue;
          }
          final itemPngs = <String, Uint8List>{};
          for (final item in board.items) {
            final rect = item.pixelRect(width, height);
            if (item.kind == LayoutItemKind.widget) {
              final wid = int.tryParse(item.sourceId);
              if (wid == null) continue;
              final snap = await widgetDriver.captureWidgetSnapshot(
                appWidgetId: wid,
                width: rect.width,
                height: rect.height,
                scaleFactor: item.scaleFactor,
                targetDensity: metrics.effectiveDensity,
              );
              if (snap != null && snap.isNotEmpty) {
                itemPngs[item.id] = snap;
              }
            } else {
              final match = CapturedNotification.selectBestForPackage(
                capturedNotifs,
                item.sourceId,
              );
              if (match == null) continue;
              NotificationAssets? assets;
              if (item.privacyFilter == MirrorPrivacyFilter.full &&
                  (match.hasVisuals || match.hasLargeIcon)) {
                assets = await notifDriver.getNotificationAssets(match.key);
              }
              itemPngs[item.id] = await renderNotificationCardPng(
                match,
                width: rect.width,
                height: rect.height,
                privacyFilter: item.privacyFilter,
                assets: assets,
              );
            }
          }
          if (itemPngs.isEmpty) {
            skippedCount++;
            continue;
          }
          png = await composeLayoutPng(
            board,
            width: width,
            height: height,
            itemPngs: itemPngs,
          );
        }

        if (png == null || png.isEmpty) {
          skippedCount++;
          continue;
        }
        contentKey ??= mirrorContentHash(png);
        if (!rule.hasNewContentFor(targetKey, contentKey)) {
          debugPrint(
            '[bg_mirror] rule=${rule.id} target=$targetKey skipped: identical pixels ($contentKey)',
          );
          skippedCount++;
          continue;
        }

        final effectiveRefreshMode = rule.lastSentByTargetMs[targetKey] == null
            ? 'full'
            : rule.refreshMode;
        final matchingMode = cfg?.driveModes
            .where((m) => m.supported && m.name == effectiveRefreshMode)
            .firstOrNull;
        final report = await ble.sendTestPattern(
          refreshMode: effectiveRefreshMode,
          algorithm: rule.algorithm,
          colorSchemeWire: colorSchemeWire,
          driveMode: matchingMode?.modeIndex,
          encodedImage: png,
          rotationDeg: 0,
          fitMode: 'contain',
          contrast: 1.0,
          autoContrast: rule.autoContrast,
          trigger: 'background_mirror',
        );
        debugPrint(
          '[bg_mirror] rule=${rule.id} target=$targetKey mode=${rule.refreshMode} '
          'outcome=${report?.outcome ?? "null"}',
        );
        if (report != null && report.outcome == 'completed') {
          sentCount++;
          await ruleStore.recordSent(
            rule.id,
            targetKey,
            DateTime.now().millisecondsSinceEpoch,
            contentKey: contentKey,
          );
        } else {
          failCount++;
        }
      }

      status = failCount > 0 && sentCount == 0 ? 'error' : 'ok';
      summary = 'sent=$sentCount failed=$failCount skipped=$skippedCount';
    } finally {
      ble.dispose();
      ruleStore.dispose();
      layoutStore.dispose();
    }
  } catch (err) {
    status = 'error';
    summary = err.toString();
  } finally {
    try {
      await _bgChannel.invokeMethod<bool>('finishRun', {
        'status': status,
        'summary': summary,
      });
    } catch (_) {
      // Service may already be shutting down on safety timeout.
    }
  }
}
