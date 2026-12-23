// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:io' show Directory, Platform;
import 'dart:typed_data';
import 'dart:ui' as ui;

import 'package:flutter/foundation.dart' show kIsWeb;
import 'package:flutter/material.dart';

import 'src/android/android_mirror_feature.dart';
import 'src/android/android_mirror_screens.dart';
import 'src/android/background_mirror_runner.dart';
import 'src/android/mirror_dispatcher.dart';
import 'src/android/mirror_rules.dart';
import 'src/android/notification_mirror_bridge.dart';
import 'src/android/quick_send_bridge.dart';
import 'src/android/quick_send_coordinator.dart';
import 'src/android/widget_layout_composer.dart';
import 'src/android/widget_mirror_bridge.dart';
import 'src/battery/battery_soc.dart';
import 'src/ble/universal_ble_adapter.dart';
import 'src/bridge/studio_bridge.dart';
import 'src/gallery/gallery_asset_store.dart';
import 'src/gallery/gallery_settings.dart';
import 'src/gallery/playlist_models.dart';
import 'src/gallery/playlist_runtime.dart';
import 'src/gallery/playlist_schedule_screen.dart';
import 'src/gallery/playlist_scheduler.dart';
import 'src/gallery/playlist_transport.dart';
import 'src/intake/image_intake.dart';
import 'src/lab/dither_lab_screen.dart';
import 'src/mock/studio_mocks.dart';
import 'src/rust/api.dart' as frb;
import 'src/rust/ble.dart' as frb_ble;
import 'src/screens/display_screen_widgets.dart';
import 'src/screens/photo_studio_screen.dart';
import 'src/screens/presets_screen.dart';
import 'src/screens/settings_screen.dart';
import 'src/screens/studio_screen.dart';
import 'src/screens/tags_screen.dart';
import 'src/shell/preview_image_cache.dart';
import 'src/shell/studio_shell.dart';
import 'src/studio/photo_studio_models.dart';
import 'src/theme/studio_theme.dart';
import 'src/widgets/display_badges.dart';
import 'src/widgets/dither_loupe_controller.dart';
import 'src/widgets/split_curtain_dither_loupe.dart';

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

  AndroidMirrorFeature? _androidMirror;
  QuickSendCoordinator? _quickSendCoordinator;
  PlaylistRuntime? _playlistRuntime;
  RustTargetLeaseAdmissionGate? _playlistAdmissionGate;

  late StudioDestination _destination;
  int _colorModeWire = 0xFF;
  int? _selectedDriveMode;
  String? _lastSelectedTagKey;
  late final PreviewImageSlot _controllerPreviewSlot;
  late final PreviewImageSlot _blePreviewSlot;
  final Set<BigInt> _dismissedReportJobIds = {};
  final Map<String, LastSentPreview> _lastSentPreviews = {};
  bool _isForeground = true;

  @override
  void initState() {
    super.initState();
    _controllerPreviewSlot = PreviewImageSlot(
      onUpdated: () {
        if (mounted) setState(() {});
      },
    );
    _blePreviewSlot = PreviewImageSlot(
      onUpdated: () {
        if (mounted) setState(() {});
      },
    );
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

    unawaited(_controller.initialize());
    if (_capabilities.galleryInput) {
      unawaited(_intake.initialize());
    }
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
            if (mounted) {
              setState(() => _destination = StudioDestination.studio);
            }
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

  @override
  void didChangeAppLifecycleState(AppLifecycleState state) {
    if (state == AppLifecycleState.paused ||
        state == AppLifecycleState.hidden) {
      _isForeground = false;
      _androidMirror?.onLifecycleChanged(
        state,
        activeDestination: _destination,
      );
      if (_ble.isScanning) {
        unawaited(_ble.stopScan());
      }
    } else if (state == AppLifecycleState.detached) {
      _isForeground = false;
      _androidMirror?.onLifecycleChanged(
        state,
        activeDestination: _destination,
      );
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
    if (mounted) setState(() {});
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

  static String _schemeLabel(int wire) => colorSchemeLabel(wire);

  void _onBleChanged() {
    final selectedKey = _ble.selectedTag?.deviceKey;
    if (selectedKey != _lastSelectedTagKey) {
      _lastSelectedTagKey = selectedKey;
      _selectedDriveMode = null;
      _colorModeWire = 0xFF;
      if (selectedKey != null) {
        _androidMirror?.onSelectedTagChanged();
      }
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
    if (mounted) setState(() {});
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
    if (mounted) {
      setState(() => _destination = StudioDestination.studio);
    }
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

  Future<void> _openDitherLoupeModal() async {
    final bytes = _intake.selectedBytes;
    if (!mounted || bytes == null) return;
    final target = _resolvedBleTarget();
    final width = target?.width ?? _intake.targetWidth;
    final height = target?.height ?? _intake.targetHeight;
    final schemeWire = _colorModeWire == 0xFF
        ? (target?.colorSchemeWire ?? _intake.targetColorSchemeWire)
        : _colorModeWire;

    final loupeController = DitherLoupeController(
      panelWidth: width,
      panelHeight: height,
      colorSchemeWire: schemeWire,
      debounce: const Duration(milliseconds: 16),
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
    );
    unawaited(loupeController.setEncodedSource(bytes));

    try {
      await showDialog<void>(
        context: context,
        builder: (dialogContext) {
          return Dialog.fullscreen(
            backgroundColor: StudioColors.canvas,
            child: Scaffold(
              backgroundColor: StudioColors.canvas,
              appBar: AppBar(
                title: const Text('Dither Loupe'),
                leading: IconButton(
                  icon: const Icon(Icons.close),
                  onPressed: () => Navigator.of(dialogContext).pop(),
                ),
                actions: [
                  TextButton(
                    onPressed: () {
                      final p = loupeController.params;
                      unawaited(
                        _intake.setToneAdjustments(
                          exposure: p.exposure,
                          contrast: p.contrast,
                          saturation: p.saturation,
                          toneMapKnee: p.toneMapKnee,
                          algorithm: p.algorithm,
                          autoContrast: p.autoContrast,
                        ),
                      );
                      Navigator.of(dialogContext).pop();
                    },
                    child: const Text('Apply'),
                  ),
                ],
              ),
              body: SingleChildScrollView(
                padding: const EdgeInsets.all(16),
                child: SplitCurtainDitherLoupe(controller: loupeController),
              ),
            ),
          );
        },
      );
    } finally {
      loupeController.dispose();
    }
  }

  Future<bool> _sendPreparedRequest(
    PreparedStudioSendRequest request, {
    ui.Image? capturedImage,
    frb.PreviewResponse? capturedPreview,
    ({int width, int height, int colorSchemeWire})? target,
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
      if (mounted && completed && capturedImage != null) {
        final prev = _lastSentPreviews.remove(request.deviceKey);
        prev?.image.dispose();
        _lastSentPreviews[request.deviceKey] = LastSentPreview(
          image: capturedImage,
          width:
              capturedPreview?.width ??
              (report.panelWidth > 0 ? report.panelWidth : target?.width ?? 800),
          height:
              capturedPreview?.height ??
              (report.panelHeight > 0
                  ? report.panelHeight
                  : target?.height ?? 480),
          colorSchemeWire:
              capturedPreview?.colorSchemeWire ?? report.colorSchemeWire,
          algorithm: request.algorithm,
          paletteId: capturedPreview?.paletteId,
        );
        setState(() {});
      } else {
        capturedImage?.dispose();
      }
      return completed;
    } catch (_) {
      capturedImage?.dispose();
      return false;
    }
  }

  Future<bool> _sendToSelectedTag({
    String trigger = 'foreground',
    String refreshModeOverride = 'full',
    String? fitModeOverride,
    double? contrastOverride,
  }) async {
    final photo = _intake.selectedBytes;
    final tag = _ble.selectedTag;
    if (photo == null || tag == null) return false;

    final capturedImage = _blePreviewSlot.image?.clone();
    final capturedPreview = _intake.preview;
    final target = _resolvedBleTarget();
    final cfg = _ble.selectedTagConfig;
    final driveModeOverride = refreshModeOverride == 'full'
        ? (fitModeOverride != null ? 0 : _selectedDriveMode)
        : (cfg?.driveModes
                  .where((m) => m.supported && m.name == refreshModeOverride)
                  .firstOrNull
                  ?.modeIndex ??
              _selectedDriveMode);

    final request = PreparedStudioSendRequest(
      deviceKey: tag.deviceKey,
      encodedImage: photo,
      refreshMode: refreshModeOverride,
      algorithm: _intake.algorithm,
      colorSchemeWire: _colorModeWire,
      driveMode: driveModeOverride,
      rotationDeg: _intake.rotationDeg,
      fitMode: fitModeOverride ?? _intake.fitMode,
      contrast: contrastOverride ?? _intake.contrast,
      exposure: _intake.exposure,
      saturation: _intake.saturation,
      toneMapKnee: _intake.toneMapKnee,
      autoContrast: _intake.autoContrast,
      trigger: trigger,
    );
    return _sendPreparedRequest(
      request,
      capturedImage: capturedImage,
      capturedPreview: capturedPreview,
      target: target,
    );
  }

  String _resolvePlaylistStorePath() {
    final configured = _platformConfig.playlistStatePath;
    if (configured != null && configured.isNotEmpty) return configured;
    if (!kIsWeb) {
      final envHome =
          Platform.environment['XDG_DATA_HOME'] ?? Platform.environment['HOME'];
      if (envHome != null && envHome.isNotEmpty) {
        return '$envHome/.local/share/opendisplay_studio/playlist_schedule_v1.json';
      }
      return '${Directory.systemTemp.path}/opendisplay_studio/playlist_schedule_v1.json';
    }
    return 'playlist_schedule_v1.json';
  }

  PlaylistRuntime _ensurePlaylistRuntime() {
    final existing = _playlistRuntime;
    if (existing != null && !existing.isDisposed) return existing;

    final clock = const SystemPlaylistClock();
    final store = kIsWeb
        ? InMemoryPlaylistStateStore()
        : FilePlaylistStateStore(filePath: _resolvePlaylistStorePath());
    final gate = RustTargetLeaseAdmissionGate();
    _playlistAdmissionGate = gate;
    final transport = PlatformAdapterPlaylistTransport(
      capabilities: _platformConfig,
      transportKind: kIsWeb
          ? PlaylistTransportKind.webBluetooth
          : PlaylistTransportKind.ble,
      evidenceKind: VerificationEvidenceKind.physical,
      delegate: BleControllerPlaylistTransport(ble: _ble),
      clock: clock,
    );
    final targetProfiles = <String, TargetDisplayProfile>{};
    for (final tag in _ble.visibleTags) {
      final cfg = _ble.cachedConfigFor(tag.deviceKey);
      final wire = cfg?.colorSchemeWire ?? 0;
      targetProfiles[tag.deviceKey] = TargetDisplayProfile(
        targetId: tag.deviceKey,
        width: cfg?.panelWidth ?? 800,
        height: cfg?.panelHeight ?? 480,
        colorSchemeWire: wire,
        supportsColor: wire != 0 && wire != 5 && wire != 6,
      );
    }
    final scheduler = PlaylistScheduler(
      assetStore: InMemoryGalleryAssetStore(),
      transport: transport,
      admissionGate: gate,
      clock: clock,
      stateStore: store,
      targetProfiles: targetProfiles,
    );
    if (scheduler.playlistOf('studio-default') == null) {
      scheduler.registerPlaylist(
        PlaylistDefinition(
          id: 'studio-default',
          name: 'Studio Schedule',
          assetIds: const [],
          targetIds: targetProfiles.keys.toList(),
          interval: const Duration(minutes: 15),
          playbackMode: PlaylistPlaybackMode.manual,
        ),
      );
    }
    final runtime = PlaylistRuntime(
      scheduler: scheduler,
      clock: clock,
      capabilities: _platformConfig,
      adapterTransport: transport,
      bindWidgetsLifecycle: false,
    );
    _playlistRuntime = runtime;
    return runtime;
  }

  List<PhotoStudioPanelOption> _buildPhotoStudioPanels() {
    final tags = _ble.visibleTags;
    if (tags.isEmpty) return const [];
    return [
      for (final tag in tags)
        () {
          final cfg = _ble.cachedConfigFor(tag.deviceKey);
          final w = cfg?.panelWidth ?? 800;
          final h = cfg?.panelHeight ?? 480;
          final wire = cfg?.colorSchemeWire ?? 0;
          final pct =
              estimateBatteryPercent(
                batteryMv: tag.batteryMv,
                capacityEstimatorWire: cfg?.capacityEstimatorWire ?? 0,
              ) ??
              100;
          return PhotoStudioPanelOption(
            id: tag.deviceKey,
            name: cfg?.friendlyName ?? tag.localName ?? tag.deviceKey,
            panelLabel: '${colorSchemeLabel(wire)} $w×$h',
            width: w,
            height: h,
            colorSchemeWire: wire,
            batteryPct: pct,
            connected:
                _ble.isHeard(tag.deviceKey) ||
                _ble.isLanReachable(tag.deviceKey),
          );
        }(),
    ];
  }

  Future<void> _openPhotoWorkbench() async {
    if (!mounted) return;
    final livePanels = _buildPhotoStudioPanels();
    await Navigator.of(context).push(
      MaterialPageRoute<void>(
        builder: (routeContext) => Scaffold(
          appBar: AppBar(title: const Text('Photo Studio Workbench')),
          body: PhotoStudioScreen(
            panels: livePanels.isNotEmpty ? livePanels : null,
            bridge: widget.bridge ?? RustStudioBridge(),
            onBack: () => Navigator.of(routeContext).pop(),
            onSendToTag: (req) async {
              final bytes = _intake.selectedBytes;
              if (bytes == null) {
                return PhotoStudioSendResult(
                  summaryMessage:
                      'Select a photo to send to ${req.panel.name}.',
                );
              }
              final ov = req.galleryOverrides;
              final report = await _ble.sendTestPattern(
                deviceKeyOverride: req.panel.id,
                refreshMode: 'full',
                algorithm: req.algorithm,
                colorSchemeWire: req.palette.colorSchemeWire,
                encodedImage: bytes,
                rotationDeg: ov.rotationDeg ?? 0,
                fitMode: ov.fitMode ?? 'cover',
                contrast: ov.contrast ?? 1.0,
                exposure: ov.exposure ?? 1.0,
                saturation: ov.saturation ?? 1.0,
                toneMapKnee: ov.toneMapKnee ?? 0.0,
                trigger: 'photo_workbench',
              );
              return PhotoStudioSendResult(
                summaryMessage: report != null && report.outcome == 'completed'
                    ? 'Sent to ${req.panel.name}'
                    : (report?.error ?? 'Send ${report?.outcome ?? "failed"}'),
              );
            },
          ),
        ),
      ),
    );
  }

  Future<void> _openPlaylistSchedule() async {
    if (!mounted) return;
    final runtime = _ensurePlaylistRuntime();
    await Navigator.of(context).push(
      MaterialPageRoute<void>(
        builder: (_) => Scaffold(
          appBar: AppBar(title: const Text('Playlists & Schedules')),
          body: PlaylistScheduleScreen(
            runtime: runtime,
            playlistId: 'studio-default',
          ),
        ),
      ),
    );
  }

  Future<void> _openDitherLab() async {
    if (!mounted) return;
    await Navigator.of(context).push(
      MaterialPageRoute<void>(
        builder: (_) => Scaffold(
          appBar: AppBar(title: const Text('Dither Lab')),
          body: DitherLabScreen(ble: _ble, intake: _intake),
        ),
      ),
    );
  }

  @override
  void dispose() {
    WidgetsBinding.instance.removeObserver(this);
    _quickSendCoordinator?.dispose();
    _quickSendCoordinator = null;
    _androidMirror?.dispose();
    _androidMirror = null;
    _playlistRuntime?.dispose();
    _playlistRuntime = null;
    _playlistAdmissionGate?.dispose();
    _playlistAdmissionGate = null;

    _controller.removeListener(_onControllerChanged);
    _controller.dispose();
    _ble.removeListener(_onBleChanged);
    if (_ownsBle) {
      _ble.dispose();
    }
    _intake.removeListener(_onIntakeChanged);
    if (_ownsIntake) {
      _intake.dispose();
    }
    _mocks.removeListener(_onMocksChanged);
    if (_ownsMocks) {
      _mocks.dispose();
    }

    _controllerPreviewSlot.dispose();
    _blePreviewSlot.dispose();
    for (final entry in _lastSentPreviews.values) {
      entry.image.dispose();
    }
    _lastSentPreviews.clear();
    super.dispose();
  }

  String? _activeTagLabel() {
    final live = _ble.selectedTag;
    if (live == null) return null;
    final cfg = _ble.selectedTagConfig;
    final name = live.localName ?? live.deviceKey;
    if (cfg != null && cfg.panelWidth > 0) {
      return '$name · ${_schemeLabel(cfg.colorSchemeWire)}';
    }
    return name;
  }

  bool _activeTagConnected() {
    if (_ble.selectedTag != null) {
      return _ble.selectedTagConfig != null || _ble.isUploading;
    }
    return false;
  }

  String? _quickPresetTitle() {
    final live = _ble.selectedTag;
    if (live == null) return null;
    return live.localName ?? live.deviceKey;
  }

  String? _quickPresetSubtitle() {
    final cfg = _ble.selectedTagConfig;
    if (cfg != null && cfg.panelWidth > 0) {
      return '${_schemeLabel(cfg.colorSchemeWire)}, ${cfg.panelWidth}×${cfg.panelHeight} px';
    }
    return null;
  }

  @override
  Widget build(BuildContext context) {
    final connectedCount = _ble.visibleTags.length;
    final cardCallbacks = DisplayCardViewCallbacks(
      ble: _ble,
      intake: _intake,
      allowGalleryInput: _capabilities.galleryInput,
      colorModeWire: _colorModeWire,
      selectedDriveMode: _selectedDriveMode,
      decodedBlePreview: _blePreviewSlot.image,
      dismissedReportJobIds: _dismissedReportJobIds,
      lastSentPreviews: _lastSentPreviews,
      onDriveModeChanged: _onDriveModeChanged,
      onSendToSelectedTag: () => unawaited(_sendToSelectedTag()),
      onDismissReport: _onDismissReport,
      onOpenLoupe: () => unawaited(_openDitherLoupeModal()),
    );

    return StudioShell(
      destination: _destination,
      capabilities: _capabilities,
      onDestinationChanged: (next) {
        setState(() => _destination = next);
        _androidMirror?.onDestinationSelected(next);
      },
      activeTagLabel: _activeTagLabel(),
      activeTagConnected: _activeTagConnected(),
      quickPresetTitle: _quickPresetTitle(),
      quickPresetSubtitle: _quickPresetSubtitle(),
      connectedFleetCount: connectedCount,
      searchQuery: _mocks.searchQuery,
      onSearchChanged: _mocks.setSearchQuery,
      isScanning: _ble.isScanning,
      onScanPressed: () {
        if (_ble.isScanning) {
          unawaited(_ble.stopScan());
        } else {
          unawaited(_ble.discoverAndPrefetchConfigs(requestPermissions: true));
        }
      },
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
          StudioDestination.studio => StudioScreen(
            ble: _ble,
            cardCallbacks: cardCallbacks,
            onOpenPhotoWorkbench: () => unawaited(_openPhotoWorkbench()),
            onOpenPlaylistSchedule: () => unawaited(_openPlaylistSchedule()),
            onOpenDitherLab: () => unawaited(_openDitherLab()),
          ),
          StudioDestination.tags => TagsScreen(
            ble: _ble,
            cardCallbacks: cardCallbacks,
            searchQuery: _mocks.searchQuery,
            onSearchChanged: _mocks.setSearchQuery,
            showInlineSearch: width < 920,
          ),
          StudioDestination.widgets => _androidMirror != null
              ? AndroidMirrorScreenHost(
                  feature: _androidMirror!,
                  mode: AndroidMirrorScreenMode.widgetsOnly,
                  onOpenPreviewInStudio: _openMirrorPreviewInStudio,
                )
              : StudioScreen(ble: _ble, cardCallbacks: cardCallbacks),
          StudioDestination.mirror => _androidMirror != null
              ? AndroidMirrorScreenHost(
                  feature: _androidMirror!,
                  mode: nav.isGroupedMirrorOnMobile
                      ? AndroidMirrorScreenMode.grouped
                      : AndroidMirrorScreenMode.notificationsOnly,
                  onOpenPreviewInStudio: _openMirrorPreviewInStudio,
                )
              : StudioScreen(ble: _ble, cardCallbacks: cardCallbacks),
          StudioDestination.presets => const PresetsScreen(),
          StudioDestination.settings => SettingsScreen(
            wide: width >= 820,
            controller: _controller,
            ble: _ble,
            decodedPreview: _controllerPreviewSlot.image,
            showWidgetMirrorToggle: _capabilities.widgetMirror,
            widgetMirrorEnabled: _mocks.widgetMirrorEnabled,
            onWidgetMirrorEnabledChanged: _androidMirror != null
                ? _androidMirror!.setWidgetsEnabled
                : _mocks.setWidgetMirrorEnabled,
            onShowSnack: _showSnack,
          ),
        };
      },
    );
  }
}
