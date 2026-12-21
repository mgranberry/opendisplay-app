import 'package:flutter/foundation.dart';

import '../android/android_mirror_feature.dart';
import '../android/mirror_rules.dart';
import '../android/notification_mirror_bridge.dart';
import '../android/quick_send_bridge.dart';
import '../android/widget_mirror_bridge.dart';
import '../intake/image_intake.dart';
import '../shell/studio_capabilities.dart';

ImageIntakeDriver _createNoopIntakeDriver() => const NoopImageIntakeDriver();

/// Platform entry-point configuration (`OD-147`).
///
/// Supplies capabilities and lazy adapter factories so unsupported features
/// never construct controllers, subscribe to channels, read mirror storage, or
/// start timers.
class StudioPlatformConfig {
  const StudioPlatformConfig({
    required this.capabilities,
    this.autoDiscoverOnBoot,
    this.enableForegroundMirrorScheduler,
    this.clock = DateTime.now,
    this.createImageIntakeDriver,
    this.createNotificationMirrorDriver,
    this.createWidgetMirrorDriver,
    this.createQuickSendDriver,
    this.createMirrorRuleStore,
    this.queryBackgroundMirrorStatus,
  });

  /// Production configuration resolved for the current target platform.
  factory StudioPlatformConfig.forCurrentPlatform({
    bool? autoDiscoverOnBoot,
    bool? enableForegroundMirrorScheduler,
    DateTime Function() clock = DateTime.now,
  }) {
    final isAndroid = !kIsWeb && defaultTargetPlatform == TargetPlatform.android;
    return StudioPlatformConfig(
      capabilities: isAndroid
          ? const StudioCapabilities.android()
          : const StudioCapabilities.portable(),
      autoDiscoverOnBoot: autoDiscoverOnBoot,
      enableForegroundMirrorScheduler: enableForegroundMirrorScheduler,
      clock: clock,
      createImageIntakeDriver: isAndroid ? null : _createNoopIntakeDriver,
    );
  }

  /// Portable configuration (web / iOS / desktop without Android mirroring).
  const StudioPlatformConfig.portable({
    this.autoDiscoverOnBoot = false,
    this.clock = DateTime.now,
    this.createImageIntakeDriver = _createNoopIntakeDriver,
    this.createNotificationMirrorDriver,
    this.createWidgetMirrorDriver,
    this.createQuickSendDriver,
    this.createMirrorRuleStore,
    this.queryBackgroundMirrorStatus,
  }) : capabilities = const StudioCapabilities.portable(),
       enableForegroundMirrorScheduler = false;

  final StudioCapabilities capabilities;
  final bool? autoDiscoverOnBoot;
  final bool? enableForegroundMirrorScheduler;
  final DateTime Function() clock;

  final ImageIntakeDriver Function()? createImageIntakeDriver;
  final NotificationMirrorDriver Function()? createNotificationMirrorDriver;
  final WidgetMirrorDriver Function()? createWidgetMirrorDriver;
  final QuickSendDriver Function()? createQuickSendDriver;
  final MirrorRuleStore Function()? createMirrorRuleStore;
  final BackgroundMirrorStatusQuery? queryBackgroundMirrorStatus;
}
