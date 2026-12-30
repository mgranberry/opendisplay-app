import 'dart:async';

import 'package:flutter/services.dart';
import 'package:flutter/widgets.dart';

import '../ble/universal_ble_adapter.dart';
import '../bridge/studio_bridge.dart';
import 'mirror_dispatcher.dart';
import 'mirror_rules.dart';
import 'notification_mirror_bridge.dart';
import 'widget_layout_composer.dart';
import 'widget_mirror_bridge.dart';

const MethodChannel _bgChannel = MethodChannel(
  'org.opendisplay.studio/bg_mirror',
);

/// Headless Flutter entrypoint invoked by Android's `MirrorBackgroundService`.
///
/// Delegates to [MirrorDispatcher] so background and foreground mirror runs
/// share the exact same SSOT rendering, gating, and upload logic.
@pragma('vm:entry-point')
Future<void> runBackgroundMirror() async {
  WidgetsFlutterBinding.ensureInitialized();
  String status = 'ok';
  String summary = 'No due rules';
  int? nextDelayMs;

  try {
    await ensureRustLibInitialized();

    final ruleStore = MirrorRuleStore();
    final layoutStore = WidgetLayoutStore(mirrorRuleStore: ruleStore);
    final notifDriver = MethodChannelNotificationMirrorDriver();
    final widgetDriver = MethodChannelWidgetMirrorDriver();
    final ble = BleBridgeController(
      driver: UniversalBlePlatformDriver(),
      readOnlyMembership: true,
    );

    try {
      await ruleStore.load();
      await ruleStore.importNativeDemandInbox();
      await Future.wait([layoutStore.load(), ble.loadRememberedDevices()]);
      await ble.bind();

      final accessEnabled = await notifDriver.isAccessEnabled();
      final policy = await ruleStore.loadPolicy();
      final dispatcher = MirrorDispatcher(
        ble: ble,
        ruleStore: ruleStore,
        layoutStore: layoutStore,
        globalPrivacyFilter: policy.privacyFilter,
        notificationsEnabled: accessEnabled && policy.notificationsEnabled,
        widgetsEnabled: policy.widgetsEnabled,
        getLivePolicy: () async {
          final liveAccess = await notifDriver.isAccessEnabled();
          final livePolicy = await ruleStore.loadPolicy();
          return MirrorPolicy(
            notificationsEnabled: liveAccess && livePolicy.notificationsEnabled,
            widgetsEnabled: livePolicy.widgetsEnabled,
            privacyFilter: livePolicy.privacyFilter,
            generation: livePolicy.generation,
          );
        },
        getCapturedNotifications: notifDriver.getCapturedNotifications,
        getNotificationAssets: notifDriver.getNotificationAssets,
        captureWidgetSnapshot: widgetDriver.captureWidgetSnapshot,
        captureThemedWidgetSnapshot: widgetDriver.captureWidgetSnapshot,
      );

      final report = await dispatcher.dispatchDue(trigger: 'background_mirror');
      status = report.status;
      summary = report.summary;
      nextDelayMs = report.nextPendingDelayMs;
      debugPrint('[bg_mirror] $summary nextDelayMs=$nextDelayMs');
    } finally {
      await ble.close(reason: 'background_run_finished');
      ble.dispose();
      ruleStore.dispose();
      layoutStore.dispose();
    }
  } catch (err) {
    status = 'error';
    summary = err.toString();
    debugPrint('[bg_mirror] error: $err');
  } finally {
    try {
      await _bgChannel.invokeMethod<bool>('finishRun', {
        'status': status,
        'summary': summary,
        'nextDelayMs': ?nextDelayMs,
      });
    } catch (_) {
      // Service may already be shutting down on safety timeout.
    }
  }
}
