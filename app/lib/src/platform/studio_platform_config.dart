import 'package:flutter/foundation.dart';

import '../android/android_mirror_feature.dart';
import '../android/mirror_rules.dart';
import '../android/notification_mirror_bridge.dart';
import '../android/quick_send_bridge.dart';
import '../android/widget_mirror_bridge.dart';
import '../intake/desktop_quick_input.dart';
import '../intake/image_intake.dart';
import '../intake/web_image_intake_driver.dart';
import '../shell/studio_capabilities.dart';
import 'web_capabilities.dart';

/// Studio runtime platforms supported by the portable shell and gallery
/// schedule runner (`OD-147`, `OD-151`).
enum StudioRuntimePlatform {
  web,
  ios,
  android,
  macos,
  windows,
  linux;

  /// Resolves the active Flutter runtime platform.
  static StudioRuntimePlatform current() {
    if (kIsWeb) return StudioRuntimePlatform.web;
    return switch (defaultTargetPlatform) {
      TargetPlatform.iOS => StudioRuntimePlatform.ios,
      TargetPlatform.android => StudioRuntimePlatform.android,
      TargetPlatform.macOS => StudioRuntimePlatform.macos,
      TargetPlatform.windows => StudioRuntimePlatform.windows,
      TargetPlatform.linux ||
      TargetPlatform.fuchsia => StudioRuntimePlatform.linux,
    };
  }

  String get displayName => switch (this) {
    StudioRuntimePlatform.web => 'Web',
    StudioRuntimePlatform.ios => 'iOS',
    StudioRuntimePlatform.android => 'Android',
    StudioRuntimePlatform.macos => 'macOS',
    StudioRuntimePlatform.windows => 'Windows',
    StudioRuntimePlatform.linux => 'Linux',
  };

  bool get isDesktop =>
      this == StudioRuntimePlatform.macos ||
      this == StudioRuntimePlatform.windows ||
      this == StudioRuntimePlatform.linux;
}

/// Physical or browser transport adapters available across Studio platforms.
enum PlaylistTransportKind { ble, webBluetooth, threadTcp, serialUsb }

/// Support level of a transport on a specific [StudioRuntimePlatform].
enum TransportSupportState { supported, foregroundOnly, unsupported }

/// Describes whether one transport is supported on a platform and why it may
/// be restricted or unavailable.
@immutable
class PlatformTransportCapability {
  const PlatformTransportCapability({
    required this.kind,
    required this.label,
    required this.support,
    this.limitationReason,
  });

  final PlaylistTransportKind kind;
  final String label;
  final TransportSupportState support;
  final String? limitationReason;

  bool get isUsable => support != TransportSupportState.unsupported;
  bool get isUnsupported => support == TransportSupportState.unsupported;
}

/// Single authoritative platform entry-point configuration (`OD-147`, `OD-151`).
///
/// Supplies shell capabilities, transport support, scheduling limitations, and
/// lazy adapter factories so unsupported features never construct controllers,
/// subscribe to channels, read mirror storage, or start timers.
class StudioPlatformConfig {
  const StudioPlatformConfig({
    required this.capabilities,
    this.platform = StudioRuntimePlatform.linux,
    this.isSimulator = false,
    this.webBluetoothAvailable = false,
    this.autoDiscoverOnBoot,
    this.enableForegroundMirrorScheduler,
    this.clock = DateTime.now,
    this.createImageIntakeDriver,
    this.createNotificationMirrorDriver,
    this.createWidgetMirrorDriver,
    this.createQuickSendDriver,
    this.createMirrorRuleStore,
    this.queryBackgroundMirrorStatus,
    this.playlistStatePath,
    this.initialFileArgs = const [],
    this.watchedFolderPath,
  });

  /// Canonical configuration for a specific [StudioRuntimePlatform].
  factory StudioPlatformConfig.forPlatform(
    StudioRuntimePlatform platform, {
    bool? androidMirrorAvailable,
    bool isSimulator = false,
    bool? webBluetoothAvailable,
    bool? autoDiscoverOnBoot,
    bool? enableForegroundMirrorScheduler,
    DateTime Function() clock = DateTime.now,
    String? playlistStatePath,
    List<String> initialFileArgs = const [],
    String? watchedFolderPath,
  }) {
    final isAndroid = platform == StudioRuntimePlatform.android;
    final isWeb = platform == StudioRuntimePlatform.web;
    final hasMirror = androidMirrorAvailable ?? isAndroid;
    final resolvedWebBt =
        webBluetoothAvailable ?? (isWeb && detectWebBluetoothAvailable());
    final resolvedAutoDiscover = autoDiscoverOnBoot ?? (isWeb ? false : null);
    final ImageIntakeDriver Function()? intakeFactory;
    if (isAndroid) {
      intakeFactory = null;
    } else if (isWeb) {
      intakeFactory = createWebImageIntakeDriver;
    } else if (platform.isDesktop) {
      final frozenArgs = List<String>.unmodifiable(initialFileArgs);
      intakeFactory = () =>
          createDesktopImageIntakeDriver(initialFilePaths: frozenArgs);
    } else {
      intakeFactory = createFileSelectorImageIntakeDriver;
    }
    return StudioPlatformConfig(
      platform: platform,
      isSimulator: isSimulator,
      webBluetoothAvailable: resolvedWebBt,
      capabilities: hasMirror
          ? const StudioCapabilities.android()
          : const StudioCapabilities.portable(),
      autoDiscoverOnBoot: resolvedAutoDiscover,
      enableForegroundMirrorScheduler: enableForegroundMirrorScheduler,
      clock: clock,
      createImageIntakeDriver: intakeFactory,
      playlistStatePath: playlistStatePath,
      initialFileArgs: List<String>.unmodifiable(initialFileArgs),
      watchedFolderPath: watchedFolderPath,
    );
  }

  /// Production configuration resolved for the current target platform.
  factory StudioPlatformConfig.forCurrentPlatform({
    bool isSimulator = false,
    bool? webBluetoothAvailable,
    bool? autoDiscoverOnBoot,
    bool? enableForegroundMirrorScheduler,
    DateTime Function() clock = DateTime.now,
    String? playlistStatePath,
    List<String> initialFileArgs = const [],
    String? watchedFolderPath,
  }) {
    return StudioPlatformConfig.forPlatform(
      StudioRuntimePlatform.current(),
      isSimulator: isSimulator,
      webBluetoothAvailable: webBluetoothAvailable,
      autoDiscoverOnBoot: autoDiscoverOnBoot,
      enableForegroundMirrorScheduler: enableForegroundMirrorScheduler,
      clock: clock,
      playlistStatePath: playlistStatePath,
      initialFileArgs: initialFileArgs,
      watchedFolderPath: watchedFolderPath,
    );
  }

  /// Portable configuration (web / iOS / desktop without Android mirroring).
  const StudioPlatformConfig.portable({
    this.platform = StudioRuntimePlatform.linux,
    this.isSimulator = false,
    this.webBluetoothAvailable = false,
    this.autoDiscoverOnBoot = false,
    this.clock = DateTime.now,
    this.createImageIntakeDriver = createFileSelectorImageIntakeDriver,
    this.createNotificationMirrorDriver,
    this.createWidgetMirrorDriver,
    this.createQuickSendDriver,
    this.createMirrorRuleStore,
    this.queryBackgroundMirrorStatus,
    this.playlistStatePath,
    this.initialFileArgs = const [],
    this.watchedFolderPath,
  }) : capabilities = const StudioCapabilities.portable(),
       enableForegroundMirrorScheduler = false;

  final StudioCapabilities capabilities;
  final StudioRuntimePlatform platform;
  final bool isSimulator;
  final bool webBluetoothAvailable;
  final bool? autoDiscoverOnBoot;
  final bool? enableForegroundMirrorScheduler;
  final DateTime Function() clock;
  final String? playlistStatePath;
  final List<String> initialFileArgs;
  final String? watchedFolderPath;

  final ImageIntakeDriver Function()? createImageIntakeDriver;
  final NotificationMirrorDriver Function()? createNotificationMirrorDriver;
  final WidgetMirrorDriver Function()? createWidgetMirrorDriver;
  final QuickSendDriver Function()? createQuickSendDriver;
  final MirrorRuleStore Function()? createMirrorRuleStore;
  final BackgroundMirrorStatusQuery? queryBackgroundMirrorStatus;

  String get platformLabel => platform.displayName;
  bool get androidMirrorAvailable => capabilities.hasAnyMirrorSource;

  bool get supportsBackgroundScheduling => platform.isDesktop;

  bool get hasBackgroundLimitation => !supportsBackgroundScheduling;

  String get backgroundLimitationSummary => switch (platform) {
    StudioRuntimePlatform.web =>
      'Web browsers suspend background tabs. Playlists advance on local '
          'timers while this tab is active and re-evaluate to one current '
          'slot on resume.',
    StudioRuntimePlatform.ios =>
      'iOS suspends app timers in the background. Playlists advance '
          'while OpenDisplay Studio is active in the foreground and skip '
          'missed slots to one current slot on resume.',
    StudioRuntimePlatform.android =>
      'Android foreground runtime executes playlist timers independently '
          'of notification and widget mirroring. Background execution when '
          'the app is suspended requires native background scheduling.',
    StudioRuntimePlatform.macos ||
    StudioRuntimePlatform.windows ||
    StudioRuntimePlatform.linux =>
      '${platform.displayName} schedules run while OpenDisplay Studio '
          'is open. System sleep or app exit suspends timers and re-evaluates '
          'to one current slot on wake.',
  };

  List<PlatformTransportCapability> get transports => switch (platform) {
    StudioRuntimePlatform.web => [
      PlatformTransportCapability(
        kind: PlaylistTransportKind.webBluetooth,
        label: 'Web Bluetooth',
        support: webBluetoothAvailable
            ? TransportSupportState.foregroundOnly
            : TransportSupportState.unsupported,
        limitationReason: webBluetoothAvailable
            ? 'Requires an active foreground tab and a user gesture to open '
                  'the browser Bluetooth chooser.'
            : probeWebRuntimeCapabilities().bluetoothLimitationReason,
      ),
      const PlatformTransportCapability(
        kind: PlaylistTransportKind.ble,
        label: 'Native BLE',
        support: TransportSupportState.unsupported,
        limitationReason: 'Native BLE sockets are unavailable in browser sandboxes; use Web Bluetooth.',
      ),
      const PlatformTransportCapability(
        kind: PlaylistTransportKind.threadTcp,
        label: 'Thread TCP',
        support: TransportSupportState.unsupported,
        limitationReason:
            'Raw TCP sockets are unavailable in browser sandboxes.',
      ),
      const PlatformTransportCapability(
        kind: PlaylistTransportKind.serialUsb,
        label: 'USB Serial',
        support: TransportSupportState.unsupported,
        limitationReason: 'USB Serial gallery transport is not enabled on Web.',
      ),
    ],
    StudioRuntimePlatform.ios => const [
      PlatformTransportCapability(
        kind: PlaylistTransportKind.ble,
        label: 'CoreBluetooth BLE',
        support: TransportSupportState.foregroundOnly,
        limitationReason:
            'Scheduled playlist sends run while the app is foregrounded.',
      ),
      PlatformTransportCapability(
        kind: PlaylistTransportKind.threadTcp,
        label: 'Thread TCP',
        support: TransportSupportState.foregroundOnly,
        limitationReason:
            'Local network sockets suspend when iOS backgrounds the app.',
      ),
      PlatformTransportCapability(
        kind: PlaylistTransportKind.serialUsb,
        label: 'USB Serial',
        support: TransportSupportState.unsupported,
        limitationReason:
            'iOS does not expose raw USB serial adapters to Studio.',
      ),
      PlatformTransportCapability(
        kind: PlaylistTransportKind.webBluetooth,
        label: 'Web Bluetooth',
        support: TransportSupportState.unsupported,
        limitationReason: 'Web Bluetooth is only used on Web.',
      ),
    ],
    StudioRuntimePlatform.android => const [
      PlatformTransportCapability(
        kind: PlaylistTransportKind.ble,
        label: 'Android BLE',
        support: TransportSupportState.supported,
      ),
      PlatformTransportCapability(
        kind: PlaylistTransportKind.threadTcp,
        label: 'Thread TCP',
        support: TransportSupportState.supported,
      ),
      PlatformTransportCapability(
        kind: PlaylistTransportKind.serialUsb,
        label: 'USB Serial',
        support: TransportSupportState.supported,
      ),
      PlatformTransportCapability(
        kind: PlaylistTransportKind.webBluetooth,
        label: 'Web Bluetooth',
        support: TransportSupportState.unsupported,
        limitationReason: 'Use Android BLE instead of Web Bluetooth.',
      ),
    ],
    StudioRuntimePlatform.macos ||
    StudioRuntimePlatform.windows ||
    StudioRuntimePlatform.linux => const [
      PlatformTransportCapability(
        kind: PlaylistTransportKind.ble,
        label: 'Desktop BLE',
        support: TransportSupportState.supported,
      ),
      PlatformTransportCapability(
        kind: PlaylistTransportKind.threadTcp,
        label: 'Thread TCP',
        support: TransportSupportState.supported,
      ),
      PlatformTransportCapability(
        kind: PlaylistTransportKind.serialUsb,
        label: 'USB Serial',
        support: TransportSupportState.supported,
      ),
      PlatformTransportCapability(
        kind: PlaylistTransportKind.webBluetooth,
        label: 'Web Bluetooth',
        support: TransportSupportState.unsupported,
        limitationReason: 'Use Desktop BLE instead of Web Bluetooth.',
      ),
    ],
  };

  List<PlatformTransportCapability> get supportedTransports =>
      List.unmodifiable(transports.where((t) => t.isUsable));

  List<PlatformTransportCapability> get unsupportedTransports =>
      List.unmodifiable(transports.where((t) => t.isUnsupported));

  bool get hasUnsupportedTransports => unsupportedTransports.isNotEmpty;

  bool supportsTransport(PlaylistTransportKind kind) {
    for (final transport in transports) {
      if (transport.kind == kind) return transport.isUsable;
    }
    return false;
  }

  PlatformTransportCapability? transportOf(PlaylistTransportKind kind) {
    for (final transport in transports) {
      if (transport.kind == kind) return transport;
    }
    return null;
  }
}
