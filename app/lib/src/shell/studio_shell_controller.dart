// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:typed_data';

import 'package:flutter/widgets.dart';

import '../android/android_intent_push_bridge.dart';
import '../android/android_mirror_feature.dart';
import '../android/mirror_dispatcher.dart';
import '../android/mirror_rules.dart';
import '../android/notification_mirror_bridge.dart';
import '../android/quick_send_bridge.dart';
import '../android/quick_send_coordinator.dart';
import '../android/widget_layout_composer.dart';
import '../android/widget_mirror_bridge.dart';
import '../ble/universal_ble_adapter.dart';
import '../bridge/studio_bridge.dart';
import '../bridge/studio_prefs_controller.dart';
import '../intake/desktop_quick_input.dart';
import '../intake/image_intake.dart';
import '../mock/studio_mocks.dart';
import '../platform/studio_platform_config.dart';
import '../rust/ble.dart' as frb_ble;
import '../widgets/studio_primitives.dart';
import 'last_sent_preview_store.dart';
import 'preview_image_cache.dart';
import 'studio_playlist_host.dart';
import 'studio_send_dispatcher.dart';
import 'studio_shell.dart';

/// Single-owner composition controller for `StudioShellPage`.
///
/// Owns shell navigation/selection state, child controller subscriptions and
/// disposal, preview image slots, and app-lifecycle fan-out.
class StudioShellController extends ChangeNotifier {
  StudioShellController({
    required StudioPlatformConfig? platformConfig,
    required StudioCapabilities? capabilities,
    required StudioDestination initialDestination,
    required StudioBridge? bridge,
    required BleBridgeController? bleController,
    required ImageIntakeController? intakeController,
    required StudioMockStore? mockStore,
    required StudioPrefsController? prefsController,
    required LastSentPreviewStore? lastSentPreviewStore,
    required bool? autoDiscoverOnBoot,
    required QuickSendDriver? quickSendDriver,
    required NotificationMirrorDriver? notificationMirrorDriver,
    required WidgetMirrorDriver? widgetMirrorDriver,
    required MirrorRuleStore? mirrorRuleStore,
    required this.onShowSnack,
  }) : _destination = initialDestination {
    controllerPreviewSlot = PreviewImageSlot(onUpdated: _notifyIfAlive);
    blePreviewSlot = PreviewImageSlot(onUpdated: _notifyIfAlive);

    this.platformConfig =
        platformConfig ?? StudioPlatformConfig.forCurrentPlatform();
    this.capabilities = capabilities ?? this.platformConfig.capabilities;

    controller = StudioUploadController(bridge: bridge ?? RustStudioBridge())
      ..addListener(_onControllerChanged);

    _ownsBle = bleController == null;
    ble =
        bleController ??
        BleBridgeController(driver: UniversalBlePlatformDriver());
    ble.addListener(_onBleChanged);

    _ownsIntake = intakeController == null;
    intake =
        intakeController ??
        ImageIntakeController(
          driver: this.capabilities.galleryInput
              ? (this.platformConfig.createImageIntakeDriver?.call() ??
                    AndroidImageIntakeDriver())
              : const NoopImageIntakeDriver(),
        );
    intake.addListener(_onIntakeChanged);

    _ownsMocks = mockStore == null;
    mocks = mockStore ?? StudioMockStore();
    mocks.addListener(_onMocksChanged);

    _ownsPrefs = prefsController == null;
    prefs = prefsController ?? StudioPrefsController();
    prefs.addListener(_notifyIfAlive);

    _ownsLastSentStore = lastSentPreviewStore == null;
    lastSentStore = lastSentPreviewStore ?? LastSentPreviewStore();
    lastSentStore.addListener(_notifyIfAlive);

    playlistHost = StudioPlaylistHost(
      platformConfig: this.platformConfig,
      ble: ble,
      intake: intake,
    );
    unawaited(playlistHost.warmDurableDataDir());

    unawaited(controller.initialize());
    if (_ownsPrefs) unawaited(prefs.load());
    if (_ownsLastSentStore) unawaited(lastSentStore.loadAll());
    if (this.capabilities.galleryInput) unawaited(intake.initialize());
    unawaited(ble.loadRememberedDevices());

    final isDefaultProductionWiring = bleController == null && bridge == null;
    _initAndroidMirror(
      notificationMirrorDriver: notificationMirrorDriver,
      widgetMirrorDriver: widgetMirrorDriver,
      mirrorRuleStore: mirrorRuleStore,
      isDefaultProductionWiring: isDefaultProductionWiring,
    );
    _initQuickSend(
      quickSendDriver: quickSendDriver,
      isDefaultProductionWiring: isDefaultProductionWiring,
    );
    _initAndroidIntentPush();
    _initDesktopWatchedFolder();
    _initDesktopDropBridge();

    _shouldAutoDiscoverOnBoot =
        autoDiscoverOnBoot ??
        this.platformConfig.autoDiscoverOnBoot ??
        isDefaultProductionWiring;
  }

  final void Function(String message) onShowSnack;

  late final StudioPlatformConfig platformConfig;
  late final StudioCapabilities capabilities;
  late final StudioUploadController controller;
  late final BleBridgeController ble;
  late final bool _ownsBle;
  late final ImageIntakeController intake;
  late final bool _ownsIntake;
  late final StudioMockStore mocks;
  late final bool _ownsMocks;
  late final StudioPrefsController prefs;
  late final bool _ownsPrefs;
  late final LastSentPreviewStore lastSentStore;
  late final bool _ownsLastSentStore;
  late final StudioPlaylistHost playlistHost;
  late final PreviewImageSlot controllerPreviewSlot;
  late final PreviewImageSlot blePreviewSlot;
  late final bool _shouldAutoDiscoverOnBoot;

  AndroidMirrorFeature? androidMirror;
  QuickSendCoordinator? quickSendCoordinator;
  AndroidIntentPushBridge? androidIntentPushBridge;
  DesktopWatchedFolderController? watchedFolder;
  DesktopDropChannelBridge? desktopDropBridge;

  StudioDestination _destination;
  int _colorModeWire = 0xFF;
  int? _selectedDriveMode;
  String? _lastSelectedTagKey;
  final Set<BigInt> _dismissedReportJobIds = {};
  bool _isForeground = true;
  bool _disposed = false;

  StudioDestination get destination => _destination;
  int get colorModeWire => _colorModeWire;
  int? get selectedDriveMode => _selectedDriveMode;
  Set<BigInt> get dismissedReportJobIds => _dismissedReportJobIds;

  String? get activeTagLabel {
    final live = ble.selectedTag;
    if (live == null) return null;
    final cfg = ble.selectedTagConfig;
    if (cfg != null && cfg.panelWidth > 0) {
      return '${live.localName ?? live.deviceKey} · ${colorSchemeLabel(cfg.colorSchemeWire)}';
    }
    return live.localName ?? live.deviceKey;
  }

  bool get activeTagConnected {
    final live = ble.selectedTag;
    return live != null && (ble.selectedTagConfig != null || ble.isUploading);
  }

  String? get quickPresetTitle =>
      ble.selectedTag?.localName ?? ble.selectedTag?.deviceKey;

  String? get quickPresetSubtitle {
    final cfg = ble.selectedTagConfig;
    if (cfg == null || cfg.panelWidth <= 0) return null;
    return '${colorSchemeLabel(cfg.colorSchemeWire)}, ${cfg.panelWidth}×${cfg.panelHeight} px';
  }

  void _initAndroidMirror({
    required NotificationMirrorDriver? notificationMirrorDriver,
    required WidgetMirrorDriver? widgetMirrorDriver,
    required MirrorRuleStore? mirrorRuleStore,
    required bool isDefaultProductionWiring,
  }) {
    if (!capabilities.hasAnyMirrorSource) return;
    final enableScheduler =
        platformConfig.enableForegroundMirrorScheduler ??
        isDefaultProductionWiring;
    androidMirror = AndroidMirrorFeature(
      capabilities: capabilities,
      ble: ble,
      mocks: mocks,
      resolveDimensions: activeMirrorDimensions,
      resolveDisplayMetrics: activeDisplayMetrics,
      onShowSnack: onShowSnack,
      createNotificationDriver: notificationMirrorDriver != null
          ? () => notificationMirrorDriver
          : platformConfig.createNotificationMirrorDriver,
      createWidgetDriver: widgetMirrorDriver != null
          ? () => widgetMirrorDriver
          : platformConfig.createWidgetMirrorDriver,
      injectedRuleStore: mirrorRuleStore,
      createRuleStore: platformConfig.createMirrorRuleStore,
      queryBackgroundStatus: platformConfig.queryBackgroundMirrorStatus,
      enableForegroundScheduler: enableScheduler,
      clock: platformConfig.clock,
    )..start();
  }

  void _initQuickSend({
    required QuickSendDriver? quickSendDriver,
    required bool isDefaultProductionWiring,
  }) {
    if (!capabilities.quickSend) return;
    final driver =
        quickSendDriver ??
        platformConfig.createQuickSendDriver?.call() ??
        (isDefaultProductionWiring ? MethodChannelQuickSendDriver() : null);
    if (driver == null) return;
    quickSendCoordinator = QuickSendCoordinator(
      driver: driver,
      ble: ble,
      intake: intake,
      onShowSnack: onShowSnack,
      onNavigateToStudio: () => setDestination(StudioDestination.studio),
      onSendToSelectedTag: ({String trigger = 'quick_send'}) =>
          sendToSelectedTag(trigger: trigger),
    )..start();
  }

  void _initAndroidIntentPush() {
    if (platformConfig.platform != StudioRuntimePlatform.android) return;
    androidIntentPushBridge = AndroidIntentPushBridge(
      ble: ble,
      intake: intake,
      lastSentStore: lastSentStore,
      onShowSnack: onShowSnack,
    )..start();
  }

  void _initDesktopWatchedFolder() {
    final dirPath = platformConfig.watchedFolderPath;
    if (dirPath == null ||
        dirPath.isEmpty ||
        !platformConfig.platform.isDesktop) {
      return;
    }
    watchedFolder = DesktopWatchedFolderController(
      resolveTargetDeviceKey: () => ble.selectedTag?.deviceKey,
      onDispatchImage:
          ({
            required String path,
            required Uint8List bytes,
            required String mimeType,
            required String fingerprint,
          }) async {
            if (_disposed) return DesktopAutoPushOutcome.cancelled;
            if (ble.selectedTag == null) {
              return DesktopAutoPushOutcome.skippedNoTarget;
            }
            await intake.loadInMemoryImage(
              bytes,
              id: 'watch_$fingerprint',
              mimeType: mimeType,
            );
            final ok = await sendToSelectedTag(trigger: 'watched_folder');
            if (ok) return DesktopAutoPushOutcome.sent;
            final report = ble.lastReport;
            if (report != null && report.outcome == 'cancelled') {
              return DesktopAutoPushOutcome.cancelled;
            }
            return DesktopAutoPushOutcome.failed;
          },
    );
    unawaited(watchedFolder!.start(dirPath));
  }

  void _initDesktopDropBridge() {
    if (!platformConfig.platform.isDesktop) return;
    desktopDropBridge = DesktopDropChannelBridge(
      onFilesDropped: (paths) async {
        await ingestDroppedPaths(paths);
      },
    )..start();
  }

  /// Desktop `Ctrl+V` / `Cmd+V` quick input: pastes an image (or copied image
  /// file path) from the OS clipboard into Photo Studio (`OD-44`).
  Future<DesktopQuickInputResult> pasteImageFromClipboard() async {
    if (_disposed) {
      return const DesktopQuickInputEmpty(message: 'Studio closed');
    }
    final driver = intake.driver;
    if (driver is! DesktopImageIntakeDriver) {
      return const DesktopQuickInputEmpty(
        message: 'Clipboard image paste is handled by the active platform',
      );
    }
    final res = await driver.pasteFromClipboard(
      targetKey: ble.selectedTag?.deviceKey,
    );
    if (_disposed) return res;
    switch (res) {
      case DesktopQuickInputLoaded():
        setDestination(StudioDestination.studio);
        onShowSnack('Pasted image into Studio');
      case DesktopQuickInputDuplicateSkipped():
        onShowSnack('Image already loaded in Studio');
      case DesktopQuickInputEmpty(:final message):
        onShowSnack(message);
      case DesktopQuickInputRejected(:final report):
        onShowSnack(report.summaryMessage);
    }
    return res;
  }

  /// Desktop drag-and-drop / tray-drop quick input: validates and routes
  /// dropped image file paths into Photo Studio (`OD-44`).
  Future<DesktopQuickInputResult> ingestDroppedPaths(List<String> paths) async {
    if (_disposed) {
      return const DesktopQuickInputEmpty(message: 'Studio closed');
    }
    final driver = intake.driver;
    if (driver is! DesktopImageIntakeDriver) {
      return const DesktopQuickInputEmpty(
        message: 'Dropped file intake is unavailable on this platform',
      );
    }
    final res = await driver.ingestDroppedPaths(
      paths,
      targetKey: ble.selectedTag?.deviceKey,
    );
    if (_disposed) return res;
    switch (res) {
      case DesktopQuickInputLoaded(:final acceptedCount, :final report):
        setDestination(StudioDestination.studio);
        if (report != null && report.hasRejections) {
          onShowSnack(report.summaryMessage);
        } else {
          onShowSnack(
            acceptedCount == 1
                ? 'Loaded dropped image into Studio'
                : 'Loaded $acceptedCount dropped images into Studio',
          );
        }
      case DesktopQuickInputDuplicateSkipped():
        onShowSnack('Dropped image already loaded in Studio');
      case DesktopQuickInputEmpty(:final message):
        onShowSnack(message);
      case DesktopQuickInputRejected(:final report):
        onShowSnack(report.summaryMessage);
    }
    return res;
  }

  void maybeAutoDiscoverOnBoot() {
    if (_shouldAutoDiscoverOnBoot) {
      unawaited(ble.discoverAndPrefetchConfigs(requestPermissions: false));
    }
  }

  void _notifyIfAlive() {
    if (!_disposed) notifyListeners();
  }

  void handleAppLifecycleState(AppLifecycleState state) {
    if (_disposed) return;
    if (state == AppLifecycleState.paused ||
        state == AppLifecycleState.hidden) {
      _isForeground = false;
      androidMirror?.onLifecycleChanged(state, activeDestination: _destination);
      playlistHost.onLifecycleChanged(state);
      if (ble.isScanning) unawaited(ble.stopScan());
    } else if (state == AppLifecycleState.detached) {
      _isForeground = false;
      androidMirror?.onLifecycleChanged(state, activeDestination: _destination);
      playlistHost.onLifecycleChanged(state);
      unawaited(ble.retireAll('engine_detached', newStatus: null));
    } else if (state == AppLifecycleState.resumed) {
      final wasForeground = _isForeground;
      _isForeground = true;
      unawaited(quickSendCoordinator?.checkPending());
      quickSendCoordinator?.syncTile();
      if (!wasForeground) {
        androidMirror?.onLifecycleChanged(
          state,
          activeDestination: _destination,
        );
        playlistHost.onLifecycleChanged(state);
      }
    }
  }

  void setDestination(StudioDestination next, {bool notifyMirror = false}) {
    if (_disposed) return;
    _destination = next;
    _notifyIfAlive();
    if (notifyMirror) {
      androidMirror?.onDestinationSelected(next);
    }
  }

  void toggleScan() {
    if (_disposed) return;
    unawaited(
      ble.isScanning
          ? ble.stopScan()
          : ble.discoverAndPrefetchConfigs(requestPermissions: true),
    );
  }

  void openAddClaimTag() {
    if (_disposed) return;
    _destination = StudioDestination.tags;
    _notifyIfAlive();
    if (!ble.isScanning) {
      unawaited(ble.discoverAndPrefetchConfigs(requestPermissions: true));
    }
  }

  void jumpToStudioForDisplay(String deviceKey) {
    if (_disposed) return;
    final tag = ble.visibleTags
        .where((t) => t.deviceKey == deviceKey)
        .firstOrNull;
    if (tag != null) ble.selectTag(tag);
    _destination = StudioDestination.studio;
    _notifyIfAlive();
  }

  ResolvedBleTarget? resolvedBleTarget() => resolveStudioBleTarget(ble);

  ({int width, int height}) activeMirrorDimensions() =>
      resolveActiveMirrorDimensions(ble);

  DisplayMetricsSpec activeDisplayMetrics() => resolveActiveDisplayMetrics(ble);

  void _onMocksChanged() {
    androidMirror?.onMocksChanged();
    _notifyIfAlive();
  }

  void _onBleChanged() {
    if (_disposed) return;
    final selectedKey = ble.selectedTag?.deviceKey;
    if (selectedKey != _lastSelectedTagKey) {
      _lastSelectedTagKey = selectedKey;
      _selectedDriveMode = null;
      _colorModeWire = 0xFF;
      blePreviewSlot.clear();
      final driver = intake.driver;
      if (driver is DesktopImageIntakeDriver) {
        driver.clearDuplicateGuard();
      }
      if (selectedKey != null) androidMirror?.onSelectedTagChanged();
    }
    final target = resolvedBleTarget();
    if (target != null) {
      intake.setDisplayTarget(
        width: target.width,
        height: target.height,
        colorSchemeWire: _colorModeWire == 0xFF
            ? target.colorSchemeWire
            : _colorModeWire,
      );
    }
    quickSendCoordinator?.syncTile();
    _notifyIfAlive();
  }

  void _onIntakeChanged() {
    if (_disposed) return;
    final p = intake.preview;
    if (p != null) {
      blePreviewSlot.update(
        pixels: p.previewRgba,
        width: p.width,
        height: p.height,
        generation: p.generation,
        currentSourceGeneration: () => intake.previewGeneration,
      );
    } else {
      blePreviewSlot.clear();
    }
    _notifyIfAlive();
  }

  void _onControllerChanged() {
    if (_disposed) return;
    final preview = controller.latestPreview;
    final rgba = controller.previewRgba;
    if (preview != null && rgba != null) {
      controllerPreviewSlot.update(
        pixels: rgba,
        width: preview.width,
        height: preview.height,
        generation: preview.generation,
        currentSourceGeneration: () => controller.previewGeneration,
      );
    } else {
      controllerPreviewSlot.clear();
    }
    _notifyIfAlive();
  }

  Future<void> openMirrorPreviewInStudio(Uint8List png, String id) async {
    await intake.setFitMode(MirrorRenderProfile.fitMode);
    await intake.setAlgorithm(MirrorRenderProfile.algorithm);
    await intake.setAutoContrast(MirrorRenderProfile.autoContrast);
    await intake.loadInMemoryImage(png, id: id);
    setDestination(StudioDestination.studio);
  }

  void onDriveModeChanged(int? modeIdx) {
    final cfg = ble.selectedTagConfig;
    if (_disposed || cfg == null) return;
    if (modeIdx == null) {
      _selectedDriveMode = null;
      _colorModeWire = 0xFF;
      _notifyIfAlive();
      intake.setDisplayTarget(
        width: cfg.panelWidth,
        height: cfg.panelHeight,
        colorSchemeWire: cfg.colorSchemeWire,
      );
      return;
    }
    for (final mode in cfg.driveModes) {
      if (mode.modeIndex == modeIdx) {
        _selectedDriveMode = mode.modeIndex;
        _colorModeWire = mode.colorSchemeWire;
        _notifyIfAlive();
        intake.setDisplayTarget(
          width: cfg.panelWidth,
          height: cfg.panelHeight,
          colorSchemeWire: mode.colorSchemeWire,
        );
        break;
      }
    }
  }

  void onDismissReport(frb_ble.TransferSessionReport report) {
    if (_disposed) return;
    if (report.outcome == 'uncertain') {
      ble.acknowledgeUncertainUpload(report.deviceKey);
    }
    _dismissedReportJobIds.add(report.jobId);
    _notifyIfAlive();
  }

  Future<void> addPhotoToPlaylist() async {
    if (await playlistHost.pickAndAddPhoto()) {
      onShowSnack('Added photo to playlist');
    }
  }

  Future<bool> sendToSelectedTag({
    String trigger = 'foreground',
    String refreshModeOverride = 'full',
  }) => dispatchStudioSendToSelectedTag(
    ble: ble,
    intake: intake,
    blePreviewSlot: blePreviewSlot,
    lastSentStore: lastSentStore,
    colorModeWire: _colorModeWire,
    selectedDriveMode: _selectedDriveMode,
    trigger: trigger,
    refreshModeOverride: refreshModeOverride,
  );

  @override
  void dispose() {
    _disposed = true;
    desktopDropBridge?.dispose();
    watchedFolder?.dispose();
    androidIntentPushBridge?.dispose();
    quickSendCoordinator?.dispose();
    androidMirror?.dispose();
    playlistHost.dispose();
    controller
      ..removeListener(_onControllerChanged)
      ..dispose();
    ble.removeListener(_onBleChanged);
    if (_ownsBle) ble.dispose();
    intake.removeListener(_onIntakeChanged);
    final driver = intake.driver;
    if (_ownsIntake) {
      intake.dispose();
      if (driver is DesktopImageIntakeDriver) {
        driver.dispose();
      }
    }
    mocks.removeListener(_onMocksChanged);
    if (_ownsMocks) mocks.dispose();
    prefs.removeListener(_notifyIfAlive);
    if (_ownsPrefs) prefs.dispose();
    lastSentStore.removeListener(_notifyIfAlive);
    if (_ownsLastSentStore) lastSentStore.dispose();
    controllerPreviewSlot.dispose();
    blePreviewSlot.dispose();
    super.dispose();
  }
}
