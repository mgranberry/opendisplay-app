// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:typed_data';
import 'dart:ui' as ui;

import 'package:flutter/material.dart';

import 'src/android/android_mirror_feature.dart';
import 'src/android/background_mirror_runner.dart';
import 'src/android/mirror_dispatcher.dart';
import 'src/android/mirror_rules.dart';
import 'src/android/notification_mirror_bridge.dart';
import 'src/android/quick_send_bridge.dart';
import 'src/android/quick_send_coordinator.dart';
import 'src/android/widget_layout_composer.dart';
import 'src/android/widget_mirror_bridge.dart';
import 'src/ble/universal_ble_adapter.dart';
import 'src/bridge/studio_bridge.dart';
import 'src/bridge/studio_prefs_controller.dart';
import 'src/editor/photo_editor_screen.dart';
import 'src/intake/image_intake.dart';
import 'src/mock/studio_mocks.dart';
import 'src/platform/studio_platform_config.dart';
import 'src/rust/api.dart' as frb;
import 'src/rust/ble.dart' as frb_ble;
import 'src/screens/automate_screen.dart';
import 'src/screens/display_screen_widgets.dart';
import 'src/screens/settings_screen.dart';
import 'src/screens/studio_screen.dart';
import 'src/screens/tags_screen.dart';
import 'src/shell/last_sent_preview_store.dart';
import 'src/shell/preview_image_cache.dart';
import 'src/shell/studio_playlist_host.dart';
import 'src/shell/studio_shell.dart';
import 'src/theme/studio_theme.dart';
import 'src/widgets/dither_loupe_controller.dart';
import 'src/widgets/split_curtain_dither_loupe.dart';
import 'src/widgets/studio_primitives.dart';

/// Top-level headless entrypoint invoked by Android's `MirrorBackgroundService`.
@pragma('vm:entry-point')
Future<void> backgroundMirrorEntrypoint() => runBackgroundMirror();

void main() {
  runApp(
    OpenDisplayStudioApp(
      platformConfig: StudioPlatformConfig.forCurrentPlatform(),
    ),
  );
}

class OpenDisplayStudioApp extends StatelessWidget {
  const OpenDisplayStudioApp({
    super.key,
    this.platformConfig,
    this.capabilities,
    this.initialDestination = StudioDestination.studio,
    this.bridge,
    this.bleController,
    this.intakeController,
    this.mockStore,
    this.prefsController,
    this.lastSentPreviewStore,
    this.autoDiscoverOnBoot,
    this.quickSendDriver,
    this.notificationMirrorDriver,
    this.widgetMirrorDriver,
    this.mirrorRuleStore,
  });

  final StudioPlatformConfig? platformConfig;
  final StudioCapabilities? capabilities;
  final StudioDestination initialDestination;
  final StudioBridge? bridge;
  final BleBridgeController? bleController;
  final ImageIntakeController? intakeController;
  final StudioMockStore? mockStore;
  final StudioPrefsController? prefsController;
  final LastSentPreviewStore? lastSentPreviewStore;
  final bool? autoDiscoverOnBoot;
  final QuickSendDriver? quickSendDriver;
  final NotificationMirrorDriver? notificationMirrorDriver;
  final WidgetMirrorDriver? widgetMirrorDriver;
  final MirrorRuleStore? mirrorRuleStore;

  @override
  Widget build(BuildContext context) {
    return MaterialApp(
      title: 'OpenDisplay Studio',
      debugShowCheckedModeBanner: false,
      theme: buildStudioTheme(),
      home: StudioShellPage(
        platformConfig: platformConfig,
        capabilities: capabilities,
        initialDestination: initialDestination,
        bridge: bridge,
        bleController: bleController,
        intakeController: intakeController,
        mockStore: mockStore,
        prefsController: prefsController,
        lastSentPreviewStore: lastSentPreviewStore,
        autoDiscoverOnBoot: autoDiscoverOnBoot,
        quickSendDriver: quickSendDriver,
        notificationMirrorDriver: notificationMirrorDriver,
        widgetMirrorDriver: widgetMirrorDriver,
        mirrorRuleStore: mirrorRuleStore,
      ),
    );
  }
}

class StudioShellPage extends StatefulWidget {
  const StudioShellPage({
    super.key,
    this.platformConfig,
    this.capabilities,
    this.initialDestination = StudioDestination.studio,
    this.bridge,
    this.bleController,
    this.intakeController,
    this.mockStore,
    this.prefsController,
    this.lastSentPreviewStore,
    this.autoDiscoverOnBoot,
    this.quickSendDriver,
    this.notificationMirrorDriver,
    this.widgetMirrorDriver,
    this.mirrorRuleStore,
  });

  final StudioPlatformConfig? platformConfig;
  final StudioCapabilities? capabilities;
  final StudioDestination initialDestination;
  final StudioBridge? bridge;
  final BleBridgeController? bleController;
  final ImageIntakeController? intakeController;
  final StudioMockStore? mockStore;
  final StudioPrefsController? prefsController;
  final LastSentPreviewStore? lastSentPreviewStore;
  final bool? autoDiscoverOnBoot;
  final QuickSendDriver? quickSendDriver;
  final NotificationMirrorDriver? notificationMirrorDriver;
  final WidgetMirrorDriver? widgetMirrorDriver;
  final MirrorRuleStore? mirrorRuleStore;

  @override
  State<StudioShellPage> createState() => _StudioShellPageState();
}

class _StudioShellPageState extends State<StudioShellPage>
    with WidgetsBindingObserver {
  late final StudioPlatformConfig _platformConfig;
  late final StudioCapabilities _capabilities;
  late final StudioUploadController _controller;
  late final BleBridgeController _ble;
  late final bool _ownsBle;
  late final ImageIntakeController _intake;
  late final bool _ownsIntake;
  late final StudioMockStore _mocks;
  late final bool _ownsMocks;
  late final StudioPrefsController _prefs;
  late final bool _ownsPrefs;
  late final LastSentPreviewStore _lastSentStore;
  late final bool _ownsLastSentStore;
  late final StudioPlaylistHost _playlistHost;

  AndroidMirrorFeature? _androidMirror;
  QuickSendCoordinator? _quickSendCoordinator;

  late StudioDestination _destination;
  int _colorModeWire = 0xFF;
  int? _selectedDriveMode;
  String? _lastSelectedTagKey;
  late final PreviewImageSlot _controllerPreviewSlot;
  late final PreviewImageSlot _blePreviewSlot;
  final Set<BigInt> _dismissedReportJobIds = {};
  bool _isForeground = true;

  @override
  void initState() {
    super.initState();
    _controllerPreviewSlot = PreviewImageSlot(onUpdated: _safeSetState);
    _blePreviewSlot = PreviewImageSlot(onUpdated: _safeSetState);

    _platformConfig =
        widget.platformConfig ?? StudioPlatformConfig.forCurrentPlatform();
    _capabilities = widget.capabilities ?? _platformConfig.capabilities;
    _destination = widget.initialDestination;

    _controller = StudioUploadController(
      bridge: widget.bridge ?? RustStudioBridge(),
    )..addListener(_onControllerChanged);

    _ownsBle = widget.bleController == null;
    _ble =
        widget.bleController ??
        BleBridgeController(driver: UniversalBlePlatformDriver());
    _ble.addListener(_onBleChanged);

    _ownsIntake = widget.intakeController == null;
    _intake =
        widget.intakeController ??
        ImageIntakeController(
          driver: _capabilities.galleryInput
              ? (_platformConfig.createImageIntakeDriver?.call() ??
                    AndroidImageIntakeDriver())
              : const NoopImageIntakeDriver(),
        );
    _intake.addListener(_onIntakeChanged);

    _ownsMocks = widget.mockStore == null;
    _mocks = widget.mockStore ?? StudioMockStore();
    _mocks.addListener(_onMocksChanged);

    _ownsPrefs = widget.prefsController == null;
    _prefs = widget.prefsController ?? StudioPrefsController();
    _prefs.addListener(_safeSetState);

    _ownsLastSentStore = widget.lastSentPreviewStore == null;
    _lastSentStore = widget.lastSentPreviewStore ?? LastSentPreviewStore();
    _lastSentStore.addListener(_safeSetState);

    _playlistHost = StudioPlaylistHost(
      platformConfig: _platformConfig,
      ble: _ble,
      intake: _intake,
    );
    unawaited(_playlistHost.warmDurableDataDir());

    unawaited(_controller.initialize());
    if (_ownsPrefs) unawaited(_prefs.load());
    if (_ownsLastSentStore) unawaited(_lastSentStore.loadAll());
    if (_capabilities.galleryInput) unawaited(_intake.initialize());
    unawaited(_ble.loadRememberedDevices());

    if (_capabilities.hasAnyMirrorSource) {
      final enableScheduler =
          _platformConfig.enableForegroundMirrorScheduler ??
          (widget.bleController == null && widget.bridge == null);
      _androidMirror = AndroidMirrorFeature(
        capabilities: _capabilities,
        ble: _ble,
        mocks: _mocks,
        resolveDimensions: _activeMirrorDimensions,
        resolveDisplayMetrics: _activeDisplayMetrics,
        onShowSnack: _showSnack,
        createNotificationDriver: widget.notificationMirrorDriver != null
            ? () => widget.notificationMirrorDriver!
            : _platformConfig.createNotificationMirrorDriver,
        createWidgetDriver: widget.widgetMirrorDriver != null
            ? () => widget.widgetMirrorDriver!
            : _platformConfig.createWidgetMirrorDriver,
        injectedRuleStore: widget.mirrorRuleStore,
        createRuleStore: _platformConfig.createMirrorRuleStore,
        queryBackgroundStatus: _platformConfig.queryBackgroundMirrorStatus,
        enableForegroundScheduler: enableScheduler,
        clock: _platformConfig.clock,
      )..start();
    }

    if (_capabilities.quickSend) {
      final quickSendDriver =
          widget.quickSendDriver ??
          _platformConfig.createQuickSendDriver?.call() ??
          ((widget.bleController == null && widget.bridge == null)
              ? MethodChannelQuickSendDriver()
              : null);
      if (quickSendDriver != null) {
        _quickSendCoordinator = QuickSendCoordinator(
          driver: quickSendDriver,
          ble: _ble,
          intake: _intake,
          onShowSnack: _showSnack,
          onNavigateToStudio: () {
            if (mounted) setState(() => _destination = StudioDestination.studio);
          },
          onSendToSelectedTag: ({String trigger = 'quick_send'}) =>
              _sendToSelectedTag(trigger: trigger),
        )..start();
      }
    }

    WidgetsBinding.instance.addObserver(this);
    final autoDiscover =
        widget.autoDiscoverOnBoot ??
        _platformConfig.autoDiscoverOnBoot ??
        (widget.bleController == null && widget.bridge == null);
    if (autoDiscover) {
      unawaited(_ble.discoverAndPrefetchConfigs(requestPermissions: false));
    }
  }

  void _safeSetState() {
    if (mounted) setState(() {});
  }

  @override
  void didChangeAppLifecycleState(AppLifecycleState state) {
    if (state == AppLifecycleState.paused ||
        state == AppLifecycleState.hidden) {
      _isForeground = false;
      _androidMirror?.onLifecycleChanged(state, activeDestination: _destination);
      _playlistHost.onLifecycleChanged(state);
      if (_ble.isScanning) unawaited(_ble.stopScan());
    } else if (state == AppLifecycleState.detached) {
      _isForeground = false;
      _androidMirror?.onLifecycleChanged(state, activeDestination: _destination);
      _playlistHost.onLifecycleChanged(state);
      unawaited(_ble.retireAll('engine_detached', newStatus: null));
    } else if (state == AppLifecycleState.resumed) {
      final wasForeground = _isForeground;
      _isForeground = true;
      unawaited(_quickSendCoordinator?.checkPending());
      _quickSendCoordinator?.syncTile();
      if (!wasForeground) {
        _androidMirror?.onLifecycleChanged(
          state,
          activeDestination: _destination,
        );
        _playlistHost.onLifecycleChanged(state);
      }
    }
  }

  void _showSnack(String message) {
    if (!mounted) return;
    ScaffoldMessenger.of(context)
      ..hideCurrentSnackBar()
      ..showSnackBar(SnackBar(content: Text(message)));
  }

  void _onMocksChanged() {
    _androidMirror?.onMocksChanged();
    _safeSetState();
  }

  ({int width, int height, int colorSchemeWire})? _resolvedBleTarget() {
    final cfg = _ble.selectedTagConfig;
    if (cfg != null && cfg.panelWidth > 0 && cfg.panelHeight > 0) {
      return (
        width: cfg.panelWidth,
        height: cfg.panelHeight,
        colorSchemeWire: cfg.colorSchemeWire,
      );
    }
    final report = _ble.lastReport;
    final selectedKey = _ble.selectedTag?.deviceKey;
    if (report != null &&
        report.panelWidth > 0 &&
        report.panelHeight > 0 &&
        (selectedKey == null || report.deviceKey == selectedKey)) {
      return (
        width: report.panelWidth,
        height: report.panelHeight,
        colorSchemeWire: report.colorSchemeWire,
      );
    }
    return null;
  }

  ({int width, int height}) _activeMirrorDimensions() {
    final target = _resolvedBleTarget();
    if (target != null && target.width > 0 && target.height > 0) {
      return (width: target.width, height: target.height);
    }
    return (
      width: MirrorRenderProfile.fallbackWidth,
      height: MirrorRenderProfile.fallbackHeight,
    );
  }

  DisplayMetricsSpec _activeDisplayMetrics() {
    final cfg = _ble.selectedTagConfig;
    final dims = _activeMirrorDimensions();
    return DisplayMetricsSpec(
      panelWidth: dims.width,
      panelHeight: dims.height,
      activeWidthMm: cfg?.activeWidthMm ?? 0,
      activeHeightMm: cfg?.activeHeightMm ?? 0,
      screenDiagonalTenthsInch: cfg?.screenDiagonalTenthsInch ?? 0,
    );
  }

  void _onBleChanged() {
    final selectedKey = _ble.selectedTag?.deviceKey;
    if (selectedKey != _lastSelectedTagKey) {
      _lastSelectedTagKey = selectedKey;
      _selectedDriveMode = null;
      _colorModeWire = 0xFF;
      _blePreviewSlot.clear();
      if (selectedKey != null) _androidMirror?.onSelectedTagChanged();
    }
    final target = _resolvedBleTarget();
    if (target != null) {
      _intake.setDisplayTarget(
        width: target.width,
        height: target.height,
        colorSchemeWire: _colorModeWire == 0xFF
            ? target.colorSchemeWire
            : _colorModeWire,
      );
    }
    _quickSendCoordinator?.syncTile();
    _safeSetState();
  }

  void _onIntakeChanged() {
    if (!mounted) return;
    final p = _intake.preview;
    if (p != null) {
      _blePreviewSlot.update(
        pixels: p.previewRgba,
        width: p.width,
        height: p.height,
        generation: p.generation,
        currentSourceGeneration: () => _intake.previewGeneration,
      );
    } else {
      _blePreviewSlot.clear();
    }
    setState(() {});
  }

  void _onControllerChanged() {
    if (!mounted) return;
    final preview = _controller.latestPreview;
    final rgba = _controller.previewRgba;
    if (preview != null && rgba != null) {
      _controllerPreviewSlot.update(
        pixels: rgba,
        width: preview.width,
        height: preview.height,
        generation: preview.generation,
        currentSourceGeneration: () => _controller.previewGeneration,
      );
    } else {
      _controllerPreviewSlot.clear();
    }
    setState(() {});
  }

  Future<void> _openMirrorPreviewInStudio(Uint8List png, String id) async {
    await _intake.setFitMode(MirrorRenderProfile.fitMode);
    await _intake.setAlgorithm(MirrorRenderProfile.algorithm);
    await _intake.setAutoContrast(MirrorRenderProfile.autoContrast);
    await _intake.loadInMemoryImage(png, id: id);
    if (mounted) setState(() => _destination = StudioDestination.studio);
  }

  void _onDriveModeChanged(int? modeIdx) {
    final cfg = _ble.selectedTagConfig;
    if (cfg == null) return;
    if (modeIdx == null) {
      setState(() {
        _selectedDriveMode = null;
        _colorModeWire = 0xFF;
      });
      _intake.setDisplayTarget(
        width: cfg.panelWidth,
        height: cfg.panelHeight,
        colorSchemeWire: cfg.colorSchemeWire,
      );
      return;
    }
    for (final mode in cfg.driveModes) {
      if (mode.modeIndex == modeIdx) {
        setState(() {
          _selectedDriveMode = mode.modeIndex;
          _colorModeWire = mode.colorSchemeWire;
        });
        _intake.setDisplayTarget(
          width: cfg.panelWidth,
          height: cfg.panelHeight,
          colorSchemeWire: mode.colorSchemeWire,
        );
        break;
      }
    }
  }

  void _onDismissReport(frb_ble.TransferSessionReport report) {
    if (report.outcome == 'uncertain') {
      _ble.acknowledgeUncertainUpload(report.deviceKey);
    }
    setState(() => _dismissedReportJobIds.add(report.jobId));
  }

  Future<bool> _sendToSelectedTag({
    String trigger = 'foreground',
    String refreshModeOverride = 'full',
  }) async {
    final photo = _intake.selectedBytes;
    final tag = _ble.selectedTag;
    if (photo == null || tag == null) return false;

    final request = PreparedStudioSendRequest(
      deviceKey: tag.deviceKey,
      encodedImage: photo,
      refreshMode: refreshModeOverride,
      algorithm: _intake.algorithm,
      colorSchemeWire: _colorModeWire,
      driveMode: _selectedDriveMode,
      rotationDeg: _intake.rotationDeg,
      fitMode: _intake.fitMode,
      contrast: _intake.contrast,
      exposure: _intake.exposure,
      saturation: _intake.saturation,
      toneMapKnee: _intake.toneMapKnee,
      autoContrast: _intake.autoContrast,
      trigger: trigger,
    );
    final currentPreview = _intake.preview;
    final matchingPreview =
        (currentPreview != null &&
            currentPreview.generation == _intake.previewGeneration)
        ? currentPreview
        : null;
    final matchingImage =
        (matchingPreview != null &&
            _blePreviewSlot.generation == matchingPreview.generation)
        ? _blePreviewSlot.image?.clone()
        : null;
    return _sendPreparedRequest(
      request,
      capturedPreview: matchingPreview,
      capturedImage: matchingImage,
      fallbackTarget: _resolvedBleTarget(),
    );
  }

  Future<bool> _sendPreparedRequest(
    PreparedStudioSendRequest request, {
    frb.PreviewResponse? capturedPreview,
    ui.Image? capturedImage,
    ({int width, int height, int colorSchemeWire})? fallbackTarget,
  }) async {
    try {
      final report = await _ble.sendTestPattern(
        deviceKeyOverride: request.deviceKey,
        refreshMode: request.refreshMode,
        algorithm: request.algorithm,
        colorSchemeWire: request.colorSchemeWire,
        driveMode: request.driveMode,
        encodedImage: request.encodedImage,
        rotationDeg: request.rotationDeg,
        fitMode: request.fitMode,
        contrast: request.contrast,
        exposure: request.exposure,
        saturation: request.saturation,
        toneMapKnee: request.toneMapKnee,
        autoContrast: request.autoContrast,
        trigger: request.trigger,
      );
      final completed = report != null && report.outcome == 'completed';
      if (completed) {
        await _lastSentStore.recordSent(
          deviceKey: request.deviceKey,
          width:
              capturedPreview?.width ??
              (report.panelWidth > 0
                  ? report.panelWidth
                  : fallbackTarget?.width ?? 800),
          height:
              capturedPreview?.height ??
              (report.panelHeight > 0
                  ? report.panelHeight
                  : fallbackTarget?.height ?? 480),
          colorSchemeWire:
              capturedPreview?.colorSchemeWire ?? report.colorSchemeWire,
          algorithm: request.algorithm,
          paletteId:
              capturedPreview?.paletteId ??
              colorSchemeLabel(report.colorSchemeWire),
          fingerprintHex: capturedPreview?.fingerprintHex ?? '',
          previewRgba: capturedPreview?.previewRgba,
          decodedImage: capturedImage,
        );
      } else {
        capturedImage?.dispose();
      }
      return completed;
    } catch (_) {
      capturedImage?.dispose();
      return false;
    }
  }

  Future<void> _addPhotoToPlaylist() async {
    if (await _playlistHost.pickAndAddPhoto()) {
      _showSnack('Added photo to playlist');
    }
  }

  Future<void> _openSplitLoupe() async {
    final bytes = _intake.selectedBytes;
    if (!mounted || bytes == null || bytes.isEmpty) return;
    final target = _resolvedBleTarget();
    final width = target?.width ?? _intake.targetWidth;
    final height = target?.height ?? _intake.targetHeight;
    final scheme = _colorModeWire == 0xFF
        ? (target?.colorSchemeWire ?? _intake.targetColorSchemeWire)
        : _colorModeWire;
    await Navigator.of(context).push(
      MaterialPageRoute<void>(
        builder: (_) => _SplitLoupeRoute(
          encodedBytes: bytes,
          panelWidth: width,
          panelHeight: height,
          colorSchemeWire: scheme,
          initialParams: DitherLoupeParams(
            exposure: _intake.exposure,
            contrast: _intake.contrast,
            saturation: _intake.saturation,
            toneMapKnee: _intake.toneMapKnee,
            algorithm: _intake.algorithm,
            autoContrast: _intake.autoContrast,
            rotationDeg: _intake.rotationDeg,
            fitMode: _intake.fitMode,
          ),
          onParamsChanged: (p) => unawaited(
            _intake.setToneAdjustments(
              exposure: p.exposure,
              contrast: p.contrast,
              saturation: p.saturation,
              toneMapKnee: p.toneMapKnee,
              algorithm: p.algorithm,
              autoContrast: p.autoContrast,
            ),
          ),
          canSend: _ble.selectedTag != null,
          onSend: () => _sendToSelectedTag(),
        ),
      ),
    );
  }

  Future<void> _openPhotoEditor(
    frb_ble.DiscoveredDisplay? tag, {
    bool autoPickOnEmpty = false,
  }) async {
    if (!mounted) return;
    await Navigator.of(context).push(
      MaterialPageRoute<void>(
        builder: (_) => PhotoEditorScreen(
          ble: _ble,
          intake: _intake,
          initialDeviceKey: tag?.deviceKey,
          initialPrefs: _prefs.prefs,
          autoPickOnEmpty: autoPickOnEmpty,
          onSendCompleted: ({
            required String deviceKey,
            required int width,
            required int height,
            required int colorSchemeWire,
            required String algorithm,
            required String paletteId,
            required String fingerprintHex,
            required Uint8List? previewRgba,
          }) => _lastSentStore.recordSent(
            deviceKey: deviceKey,
            width: width,
            height: height,
            colorSchemeWire: colorSchemeWire,
            algorithm: algorithm,
            paletteId: paletteId,
            fingerprintHex: fingerprintHex,
            previewRgba: previewRgba,
          ),
        ),
      ),
    );
  }

  Future<void> _openSettingsPage() async {
    if (!mounted) return;
    await Navigator.of(context).push(
      MaterialPageRoute<void>(
        builder: (routeContext) => Scaffold(
          appBar: AppBar(title: const Text('Settings')),
          body: SettingsScreen(
            wide: MediaQuery.sizeOf(routeContext).width >= 820,
            controller: _controller,
            ble: _ble,
            decodedPreview: _controllerPreviewSlot.image,
            prefsController: _prefs,
            onShowSnack: _showSnack,
          ),
        ),
      ),
    );
  }

  void _jumpToStudioForDisplay(String deviceKey) {
    final tag = _ble.visibleTags
        .where((t) => t.deviceKey == deviceKey)
        .firstOrNull;
    if (tag != null) _ble.selectTag(tag);
    setState(() => _destination = StudioDestination.studio);
  }

  @override
  void dispose() {
    WidgetsBinding.instance.removeObserver(this);
    _quickSendCoordinator?.dispose();
    _androidMirror?.dispose();
    _playlistHost.dispose();
    _controller
      ..removeListener(_onControllerChanged)
      ..dispose();
    _ble.removeListener(_onBleChanged);
    if (_ownsBle) _ble.dispose();
    _intake.removeListener(_onIntakeChanged);
    if (_ownsIntake) _intake.dispose();
    _mocks.removeListener(_onMocksChanged);
    if (_ownsMocks) _mocks.dispose();
    _prefs.removeListener(_safeSetState);
    if (_ownsPrefs) _prefs.dispose();
    _lastSentStore.removeListener(_safeSetState);
    if (_ownsLastSentStore) _lastSentStore.dispose();
    _controllerPreviewSlot.dispose();
    _blePreviewSlot.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    final live = _ble.selectedTag;
    final cfg = _ble.selectedTagConfig;
    final activeLabel = live == null
        ? null
        : (cfg != null && cfg.panelWidth > 0
              ? '${live.localName ?? live.deviceKey} · ${colorSchemeLabel(cfg.colorSchemeWire)}'
              : (live.localName ?? live.deviceKey));
    final cardCallbacks = DisplayCardViewCallbacks(
      ble: _ble,
      intake: _intake,
      allowGalleryInput: _capabilities.galleryInput,
      colorModeWire: _colorModeWire,
      selectedDriveMode: _selectedDriveMode,
      decodedBlePreview: _blePreviewSlot.image,
      dismissedReportJobIds: _dismissedReportJobIds,
      lastSentPreviews: _lastSentStore.previews,
      onDriveModeChanged: _onDriveModeChanged,
      onSendToSelectedTag: () => unawaited(_sendToSelectedTag()),
      onDismissReport: _onDismissReport,
      onOpenLoupe: () => unawaited(_openSplitLoupe()),
      onOpenEditor: (tag, {bool autoPickOnEmpty = false}) =>
          unawaited(_openPhotoEditor(tag, autoPickOnEmpty: autoPickOnEmpty)),
      onOpenOfflineEditor: () => unawaited(_openPhotoEditor(null)),
    );

    return StudioShell(
      destination: _destination,
      capabilities: _capabilities,
      onDestinationChanged: (next) {
        setState(() => _destination = next);
        _androidMirror?.onDestinationSelected(next);
      },
      activeTagLabel: activeLabel,
      activeTagConnected: live != null && (cfg != null || _ble.isUploading),
      quickPresetTitle: live?.localName ?? live?.deviceKey,
      quickPresetSubtitle: cfg != null && cfg.panelWidth > 0
          ? '${colorSchemeLabel(cfg.colorSchemeWire)}, ${cfg.panelWidth}×${cfg.panelHeight} px'
          : null,
      connectedFleetCount: _ble.visibleTags.length,
      searchQuery: _mocks.searchQuery,
      onSearchChanged: _mocks.setSearchQuery,
      isScanning: _ble.isScanning,
      onOpenSettings: () => unawaited(_openSettingsPage()),
      onScanPressed: () => unawaited(
        _ble.isScanning
            ? _ble.stopScan()
            : _ble.discoverAndPrefetchConfigs(requestPermissions: true),
      ),
      onAddClaimTag: () {
        setState(() => _destination = StudioDestination.tags);
        if (!_ble.isScanning) {
          unawaited(_ble.discoverAndPrefetchConfigs(requestPermissions: true));
        }
      },
      onActiveTagTap: () =>
          setState(() => _destination = StudioDestination.tags),
      bodyBuilder: (context, nav) {
        final width = MediaQuery.sizeOf(context).width;
        return switch (nav.effectiveDestination) {
          StudioDestination.studio || StudioDestination.presets => StudioScreen(
            ble: _ble,
            cardCallbacks: cardCallbacks,
          ),
          StudioDestination.tags => TagsScreen(
            ble: _ble,
            cardCallbacks: cardCallbacks,
            searchQuery: _mocks.searchQuery,
            onSearchChanged: _mocks.setSearchQuery,
            showInlineSearch: width < 920,
            onSendPhotoToDisplay: _jumpToStudioForDisplay,
          ),
          StudioDestination.widgets || StudioDestination.mirror => AutomateScreen(
            playlistRuntime: _playlistHost.ensureRuntime(),
            playlistId: 'studio-default',
            androidMirror: _androidMirror,
            onOpenPreviewInStudio: _openMirrorPreviewInStudio,
            onAddPlaylistPhoto:
                _capabilities.galleryInput ? _addPhotoToPlaylist : null,
          ),
          StudioDestination.settings => SettingsScreen(
            wide: width >= 820,
            controller: _controller,
            ble: _ble,
            decodedPreview: _controllerPreviewSlot.image,
            prefsController: _prefs,
            onShowSnack: _showSnack,
          ),
        };
      },
    );
  }
}

class _SplitLoupeRoute extends StatefulWidget {
  const _SplitLoupeRoute({
    required this.encodedBytes,
    required this.panelWidth,
    required this.panelHeight,
    required this.colorSchemeWire,
    required this.initialParams,
    required this.onParamsChanged,
    required this.canSend,
    required this.onSend,
  });

  final Uint8List encodedBytes;
  final int panelWidth;
  final int panelHeight;
  final int colorSchemeWire;
  final DitherLoupeParams initialParams;
  final ValueChanged<DitherLoupeParams> onParamsChanged;
  final bool canSend;
  final Future<bool> Function() onSend;

  @override
  State<_SplitLoupeRoute> createState() => _SplitLoupeRouteState();
}

class _SplitLoupeRouteState extends State<_SplitLoupeRoute> {
  late final DitherLoupeController _loupe;
  bool _sending = false;

  @override
  void initState() {
    super.initState();
    _loupe = DitherLoupeController(
      panelWidth: widget.panelWidth,
      panelHeight: widget.panelHeight,
      colorSchemeWire: widget.colorSchemeWire,
      initialParams: widget.initialParams,
      debounce: const Duration(milliseconds: 24),
      onParamsChanged: widget.onParamsChanged,
    );
    unawaited(_loupe.setEncodedSource(widget.encodedBytes));
  }

  @override
  void dispose() {
    _loupe.dispose();
    super.dispose();
  }

  Future<void> _handleSend() async {
    if (_sending || !widget.canSend) return;
    setState(() => _sending = true);
    try {
      final ok = await widget.onSend();
      if (mounted && ok) Navigator.of(context).pop();
    } finally {
      if (mounted) setState(() => _sending = false);
    }
  }

  @override
  Widget build(BuildContext context) {
    return Scaffold(
      key: const ValueKey('split_loupe_screen'),
      backgroundColor: StudioColors.canvas,
      appBar: AppBar(title: const Text('Split-Curtain Dither Loupe')),
      body: SingleChildScrollView(
        padding: const EdgeInsets.all(16),
        child: SplitCurtainDitherLoupe(
          controller: _loupe,
          footerAction: StudioPrimaryButton(
            label: _sending ? 'Sending…' : 'Send to Display',
            icon: Icons.send_rounded,
            busy: _sending,
            onPressed: (!widget.canSend || _sending)
                ? null
                : () => unawaited(_handleSend()),
          ),
        ),
      ),
    );
  }
}
