// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:ui' as ui;

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import 'src/android/background_mirror_runner.dart';
import 'src/android/mirror_dispatcher.dart';
import 'src/android/mirror_rules.dart';
import 'src/android/notification_mirror_bridge.dart';
import 'src/android/quick_send_bridge.dart';
import 'src/android/widget_layout_composer.dart';
import 'src/android/widget_mirror_bridge.dart';
import 'src/ble/universal_ble_adapter.dart';
import 'src/bridge/studio_bridge.dart';
import 'src/intake/image_intake.dart';
import 'src/mock/studio_mocks.dart';
import 'src/rust/api.dart' as frb;
import 'src/rust/ble.dart' as frb_ble;
import 'src/shell/studio_shell.dart';
import 'src/theme/studio_theme.dart';
import 'src/widgets/display_studio_card.dart';
import 'src/widgets/mirror_rule_sheet.dart';
import 'src/widgets/physical_epaper_preview.dart';
import 'src/widgets/studio_primitives.dart';
import 'src/widgets/transfer_progress_card.dart';
import 'src/widgets/widget_layout_editor.dart';

/// Top-level headless entrypoint invoked by Android's `MirrorBackgroundService`.
@pragma('vm:entry-point')
Future<void> backgroundMirrorEntrypoint() => runBackgroundMirror();

void main() {
  runApp(const OpenDisplayStudioApp());
}

class OpenDisplayStudioApp extends StatelessWidget {
  const OpenDisplayStudioApp({
    super.key,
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

class _LastSentPreview {
  const _LastSentPreview({
    required this.image,
    required this.width,
    required this.height,
    required this.colorSchemeWire,
    required this.algorithm,
    this.paletteId,
  });

  final ui.Image image;
  final int width;
  final int height;
  final int colorSchemeWire;
  final String algorithm;
  final String? paletteId;
}

enum _QuickSendAdmission {
  admit,
  busy,
  noDevice,
  uncertainUpload,
  permissionDenied,
}

class _AddLanDisplayDialog extends StatefulWidget {
  const _AddLanDisplayDialog();

  @override
  State<_AddLanDisplayDialog> createState() => _AddLanDisplayDialogState();
}

class _AddLanDisplayDialogState extends State<_AddLanDisplayDialog> {
  final _hostCtrl = TextEditingController();
  final _portCtrl = TextEditingController(text: '2446');
  final _nameCtrl = TextEditingController();
  String? _errorText;

  @override
  void dispose() {
    _hostCtrl.dispose();
    _portCtrl.dispose();
    _nameCtrl.dispose();
    super.dispose();
  }

  void _submit() {
    final port = int.tryParse(_portCtrl.text.trim()) ?? -1;
    final endpoint = LanEndpoint.tryParse(_hostCtrl.text, port);
    if (endpoint == null) {
      setState(() {
        _errorText = 'Enter a host and port between 1 and 65535';
      });
      return;
    }
    final name = _nameCtrl.text.trim();
    Navigator.of(context).pop((
      host: endpoint.host,
      port: endpoint.port,
      name: name.isEmpty ? null : name,
    ));
  }

  @override
  Widget build(BuildContext context) {
    return AlertDialog(
      title: const Text('Add LAN Display'),
      content: Column(
        mainAxisSize: MainAxisSize.min,
        children: [
          TextField(
            controller: _hostCtrl,
            decoration: const InputDecoration(
              labelText: 'Host or IP address',
              hintText: '192.168.1.50',
            ),
            autofocus: true,
          ),
          const SizedBox(height: 8),
          TextField(
            controller: _portCtrl,
            keyboardType: TextInputType.number,
            decoration: const InputDecoration(labelText: 'TCP Port'),
          ),
          const SizedBox(height: 8),
          TextField(
            controller: _nameCtrl,
            decoration: const InputDecoration(
              labelText: 'Display name (optional)',
            ),
          ),
          if (_errorText != null) ...[
            const SizedBox(height: 8),
            Text(
              _errorText!,
              style: TextStyle(
                color: Theme.of(context).colorScheme.error,
                fontSize: 12,
              ),
            ),
          ],
        ],
      ),
      actions: [
        TextButton(
          onPressed: () => Navigator.of(context).pop(),
          child: const Text('Cancel'),
        ),
        FilledButton(
          onPressed: _submit,
          child: const Text('Add'),
        ),
      ],
    );
  }
}

class _StudioShellPageState extends State<StudioShellPage>
    with WidgetsBindingObserver {
  late final StudioUploadController _controller;
  late final BleBridgeController _ble;
  late final bool _ownsBle;
  late final ImageIntakeController _intake;
  late final bool _ownsIntake;
  late final StudioMockStore _mocks;
  late final bool _ownsMocks;
  QuickSendDriver? _quickSend;
  StreamSubscription<void>? _quickSendSub;
  late final NotificationMirrorController _notificationMirror;
  late final WidgetMirrorController _widgetMirror;
  late final MirrorRuleStore _mirrorRules;
  late final bool _ownsMirrorRules;
  late final WidgetLayoutStore _widgetLayouts;
  final Map<String, Uint8List> _layoutItemPreviews = {};
  final Map<String, int> _layoutItemPreviewGen = {};
  int _layoutPreviewSeq = 0;
  final Map<String, Uint8List> _notifCardPreviews = {};
  final Set<String> _notifCardLoading = {};
  bool _layoutRefreshing = false;
  Map<String, Object?> _bgMirrorStatus = const {};
  Timer? _mirrorWorkTimer;
  String _lastNotifSnapshotSig = '';
  Map<String, String> _lastNotifSigByPackage = const {};
  bool _autoMirrorBusy = false;
  Uint8List? _lastMirrorPreviewPng;
  String? _lastMirrorPreviewLabel;
  String? _lastMirrorPreviewId;
  int _lastMirrorPreviewWidth = 0;
  int _lastMirrorPreviewHeight = 0;
  bool _lastMirrorPreviewIsNotification = false;
  int _mirrorPreviewGeneration = 0;

  StudioDestination _destination = StudioDestination.studio;
  late final TextEditingController _tagsSearchController =
      TextEditingController();
  int _colorModeWire = 0xFF;
  int? _selectedDriveMode;
  String? _lastSelectedTagKey;
  ui.Image? _decodedPreview;
  BigInt? _decodedGeneration;
  ui.Image? _decodedBlePreview;
  BigInt? _decodedBleGeneration;
  final Set<BigInt> _dismissedReportJobIds = {};
  final Map<String, _LastSentPreview> _lastSentPreviews = {};

  @override
  void initState() {
    super.initState();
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
        ImageIntakeController(driver: AndroidImageIntakeDriver());
    _intake.addListener(_onIntakeChanged);
    _ownsMocks = widget.mockStore == null;
    _mocks = widget.mockStore ?? StudioMockStore();
    _mocks.addListener(_onMocksChanged);
    _notificationMirror = NotificationMirrorController(
      driver:
          widget.notificationMirrorDriver ??
          MethodChannelNotificationMirrorDriver(),
    )..addListener(_onNotificationFeedChanged);
    _widgetMirror = WidgetMirrorController(
      driver: widget.widgetMirrorDriver ?? MethodChannelWidgetMirrorDriver(),
    )..addListener(_onMirrorChanged);
    _ownsMirrorRules = widget.mirrorRuleStore == null;
    _mirrorRules = (widget.mirrorRuleStore ?? MirrorRuleStore())
      ..addListener(_onMirrorChanged);
    _widgetLayouts = WidgetLayoutStore(mirrorRuleStore: _mirrorRules)
      ..addListener(_onMirrorChanged);

    unawaited(_controller.initialize());
    unawaited(_intake.initialize());
    unawaited(_ble.loadRememberedDevices());
    if (widget.mirrorRuleStore == null) {
      unawaited(
        _mirrorRules.load().then((_) async {
          if (!mounted) return;
          await _loadPersistedMirrorPolicy();
          await _widgetLayouts.load();
          if (mounted && _widgetLayouts.defaultBoard.items.isNotEmpty) {
            unawaited(_refreshLayoutPreviews());
          }
        }),
      );
    } else {
      unawaited(
        _widgetLayouts.load().then((_) {
          if (mounted && _widgetLayouts.defaultBoard.items.isNotEmpty) {
            unawaited(_refreshLayoutPreviews());
          }
        }),
      );
    }
    unawaited(_refreshBgMirrorStatus());
    if (widget.notificationMirrorDriver != null ||
        (widget.bleController == null && widget.bridge == null)) {
      unawaited(_notificationMirror.initialize());
    }
    if (widget.widgetMirrorDriver != null ||
        (widget.bleController == null && widget.bridge == null)) {
      unawaited(_widgetMirror.refresh());
    }
    // Let startup BLE discovery & initial notification burst settle first.
    _scheduleMirrorWork(const Duration(seconds: 3));
    WidgetsBinding.instance.addObserver(this);
    _quickSend =
        widget.quickSendDriver ??
        ((widget.bleController == null && widget.bridge == null)
            ? MethodChannelQuickSendDriver()
            : null);
    if (_quickSend != null) {
      _quickSendSub = _quickSend!.quickSendEvents.listen((_) {
        if (mounted) _handleQuickSendTrigger();
      }, onError: (_) {});
      unawaited(_checkPendingQuickSend());
    }
    final autoDiscover =
        widget.autoDiscoverOnBoot ??
        (widget.bleController == null && widget.bridge == null);
    if (autoDiscover) {
      unawaited(_ble.discoverAndPrefetchConfigs(requestPermissions: false));
    }
  }

  bool _isForeground = true;
  DateTime? _mirrorWorkCeiling;

  MirrorPolicy _currentMirrorPolicy() => MirrorPolicy(
    notificationsEnabled:
        _mocks.mirrorNotificationsEnabled && _notificationMirror.accessEnabled,
    widgetsEnabled: _mocks.widgetMirrorEnabled,
    privacyFilter: _mocks.privacyFilter,
  );

  /// Single serialized scheduler for foreground mirror work: waits [delay]
  /// (capped at 3 s from the first queued trigger so rapid notification bursts
  /// cannot starve dispatch), skips if paused/backgrounded or BLE is busy,
  /// then runs via [MirrorDispatcher].
  void _scheduleMirrorWork(Duration delay) {
    if (widget.bleController != null || widget.bridge != null) return;
    if (!_isForeground) return;
    final now = DateTime.now();
    var effectiveDelay = delay;
    if (delay <= const Duration(seconds: 3)) {
      _mirrorWorkCeiling ??= now.add(const Duration(seconds: 3));
      final remToCeiling = _mirrorWorkCeiling!.difference(now);
      if (remToCeiling <= Duration.zero) {
        effectiveDelay = Duration.zero;
      } else if (remToCeiling < effectiveDelay) {
        effectiveDelay = remToCeiling;
      }
    } else {
      _mirrorWorkCeiling = null;
    }
    _mirrorWorkTimer?.cancel();
    _mirrorWorkTimer = Timer(effectiveDelay, () {
      _mirrorWorkTimer = null;
      _mirrorWorkCeiling = null;
      if (!mounted || !_isForeground) return;
      if (_ble.isScanning || _ble.isProbing || _ble.isUploading) {
        _scheduleMirrorWork(const Duration(seconds: 3));
        return;
      }
      unawaited(_runDueAutoMirrorRules());
    });
  }

  void _stopForegroundMirrorTimers() {
    _mirrorWorkTimer?.cancel();
    _mirrorWorkTimer = null;
    _mirrorWorkCeiling = null;
  }

  @override
  void didChangeAppLifecycleState(AppLifecycleState state) {
    if (state == AppLifecycleState.paused ||
        state == AppLifecycleState.hidden) {
      _isForeground = false;
      _stopForegroundMirrorTimers();
      if (_ble.isScanning) {
        unawaited(_ble.stopScan());
      }
    } else if (state == AppLifecycleState.detached) {
      _isForeground = false;
      _stopForegroundMirrorTimers();
      unawaited(_ble.retireAll('engine_detached', newStatus: null));
    } else if (state == AppLifecycleState.resumed) {
      _isForeground = true;
      unawaited(_checkPendingQuickSend());
      unawaited(_mirrorRules.load());
      unawaited(_notificationMirror.refresh());
      unawaited(_widgetMirror.refresh());
      unawaited(_refreshBgMirrorStatus());
      if (_widgetLayouts.defaultBoard.items.isNotEmpty &&
          (_destination == StudioDestination.widgets ||
              _destination == StudioDestination.mirror)) {
        unawaited(_refreshLayoutPreviews());
      }
      _syncQuickSendTile();
      _scheduleMirrorWork(const Duration(seconds: 2));
    }
  }

  Future<void> _checkPendingQuickSend() async {
    final driver = _quickSend;
    if (driver == null) return;
    final pending = await driver.consumePendingQuickSend();
    if (pending && mounted) {
      _handleQuickSendTrigger();
    }
  }

  void _showSnack(String message) {
    if (!mounted) return;
    ScaffoldMessenger.of(context)
      ..hideCurrentSnackBar()
      ..showSnackBar(SnackBar(content: Text(message)));
  }

  String? _lastTileTargetName;
  String? _lastTileState;

  void _syncQuickSendTile() {
    final driver = _quickSend;
    if (driver == null) return;
    final selected = _ble.selectedTag;
    final cfg = _ble.selectedTagConfig;
    final targetName =
        cfg?.friendlyName ?? selected?.localName ?? selected?.deviceKey;
    final state = _ble.isUploading
        ? 'uploading'
        : (selected == null
              ? 'no_device'
              : ((!_ble.isLanDevice(selected.deviceKey) &&
                        _ble.status == BleAdapterStatus.permissionDenied)
                    ? 'permission_denied'
                    : 'idle'));
    if (targetName == _lastTileTargetName && state == _lastTileState) {
      return;
    }
    _lastTileTargetName = targetName;
    _lastTileState = state;
    unawaited(driver.updateTileState(targetName: targetName, state: state));
  }

  _QuickSendAdmission _checkQuickSendAdmission(frb_ble.BleDiscoveredTag? selected) {
    if (_ble.isUploading) return _QuickSendAdmission.busy;
    if (selected == null) return _QuickSendAdmission.noDevice;
    if (_ble.hasUncertainUpload(selected.deviceKey)) {
      return _QuickSendAdmission.uncertainUpload;
    }
    if (!_ble.isLanDevice(selected.deviceKey) &&
        _ble.status == BleAdapterStatus.permissionDenied) {
      return _QuickSendAdmission.permissionDenied;
    }
    return _QuickSendAdmission.admit;
  }

  void _reportQuickSendRejection(_QuickSendAdmission admission) {
    switch (admission) {
      case _QuickSendAdmission.admit:
        break;
      case _QuickSendAdmission.busy:
        _showSnack('Transfer already in progress');
        break;
      case _QuickSendAdmission.noDevice:
        _showSnack('No display selected — scan or choose a display first');
        setState(() => _destination = StudioDestination.studio);
        unawaited(_ble.discoverAndPrefetchConfigs(requestPermissions: true));
        break;
      case _QuickSendAdmission.uncertainUpload:
        _showSnack(
          'Previous send may have completed — confirm in Studio before resending',
        );
        setState(() => _destination = StudioDestination.studio);
        break;
      case _QuickSendAdmission.permissionDenied:
        _showSnack('Bluetooth permission required for Quick Send');
        setState(() => _destination = StudioDestination.studio);
        break;
    }
  }

  Future<void> _handleQuickSendTrigger() async {
    await _ble.loadRememberedDevices();
    if (!mounted) return;
    final initialAdmission = _checkQuickSendAdmission(_ble.selectedTag);
    if (initialAdmission != _QuickSendAdmission.admit) {
      _reportQuickSendRejection(initialAdmission);
      return;
    }
    final prevGen = _intake.previewGeneration;
    await _intake.pickSingle();
    if (!mounted ||
        _intake.selectedBytes == null ||
        _intake.previewGeneration == prevGen) {
      return;
    }
    final postPickAdmission = _checkQuickSendAdmission(_ble.selectedTag);
    if (postPickAdmission != _QuickSendAdmission.admit) {
      _reportQuickSendRejection(postPickAdmission);
      return;
    }
    unawaited(_sendToSelectedTag(trigger: 'quick_send'));
  }

  MirrorPolicy? _lastSavedPolicy;
  MirrorPolicy? _pendingPolicySave;
  int _editorPolicyGeneration = 0;
  bool _policyHydrated = false;

  Future<void> _loadPersistedMirrorPolicy() async {
    final policy = await _mirrorRules.loadPolicy();
    if (!mounted) return;
    // Hydrate all policy fields silently in one step BEFORE arming _policyHydrated
    // so opening a preconfigured store emits zero policy writes (`OD-145` #1).
    _mocks.hydrateMirrorPolicy(
      notificationsEnabled: policy.notificationsEnabled,
      widgetsEnabled: policy.widgetsEnabled,
      privacyFilter: policy.privacyFilter,
      notify: false,
    );
    _lastSavedPolicy = policy;
    _pendingPolicySave = null;
    _editorPolicyGeneration = policy.generation > 0
        ? policy.generation
        : _mirrorRules.policyGeneration;
    _policyHydrated = true;
    setState(() {});
  }

  void _onMocksChanged() {
    if (_tagsSearchController.text != _mocks.searchQuery) {
      _tagsSearchController.value = TextEditingValue(
        text: _mocks.searchQuery,
        selection: TextSelection.collapsed(offset: _mocks.searchQuery.length),
      );
    }
    if (_policyHydrated) {
      final policy = MirrorPolicy(
        notificationsEnabled: _mocks.mirrorNotificationsEnabled,
        widgetsEnabled: _mocks.widgetMirrorEnabled,
        privacyFilter: _mocks.privacyFilter,
        generation: _editorPolicyGeneration,
      );
      final targetBaseline = _pendingPolicySave ?? _lastSavedPolicy;
      if (policy != targetBaseline) {
        _pendingPolicySave = policy;
        final expectedGen = _editorPolicyGeneration;
        unawaited(
          _mirrorRules
              .savePolicy(
                policy,
                expectedPolicyGeneration: expectedGen > 0 ? expectedGen : null,
              )
              .then((_) {
                if (!mounted) return;
                _editorPolicyGeneration = _mirrorRules.policyGeneration;
                _lastSavedPolicy = policy.copyWith(
                  generation: _editorPolicyGeneration,
                );
                if (_pendingPolicySave == policy) {
                  _pendingPolicySave = null;
                }
              })
              .catchError((_) async {
                // Conflict with another editor/engine -> reload committed policy.
                if (mounted) await _loadPersistedMirrorPolicy();
              }),
        );
      }
    }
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

  static String _schemeLabel(int wire) {
    return switch (wire) {
      0 => 'Mono',
      1 => 'BWR',
      2 => 'BWY',
      3 => 'BWRY',
      4 => 'Spectra 6',
      5 => 'Gray4',
      6 => 'Gray16',
      7 => '7-Color',
      10 => 'BWRY 16',
      _ => 'Scheme $wire',
    };
  }

  void _onBleChanged() {
    final selectedKey = _ble.selectedTag?.deviceKey;
    if (selectedKey != _lastSelectedTagKey) {
      _lastSelectedTagKey = selectedKey;
      _selectedDriveMode = null;
      _colorModeWire = 0xFF;
      if (selectedKey != null && _widgetLayouts.defaultBoard.items.isNotEmpty) {
        unawaited(_refreshLayoutPreviews());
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
    _syncQuickSendTile();
    if (mounted) setState(() {});
  }

  void _onIntakeChanged() {
    if (!mounted) return;
    final p = _intake.preview;
    if (p != null) {
      if (_decodedBleGeneration != p.generation) {
        final gen = p.generation;
        ui.decodeImageFromPixels(
          p.previewRgba,
          p.width,
          p.height,
          ui.PixelFormat.rgba8888,
          (img) {
            if (!mounted || gen != _intake.previewGeneration) {
              img.dispose();
              return;
            }
            _decodedBlePreview?.dispose();
            setState(() {
              _decodedBlePreview = img;
              _decodedBleGeneration = gen;
            });
          },
        );
      }
    } else if (_decodedBlePreview != null) {
      _decodedBlePreview?.dispose();
      _decodedBlePreview = null;
      _decodedBleGeneration = null;
    }
    setState(() {});
  }

  void _onControllerChanged() {
    if (!mounted) return;
    final preview = _controller.latestPreview;
    final rgba = _controller.previewRgba;
    if (preview != null && rgba != null) {
      if (_decodedGeneration != preview.generation) {
        _decodeRgbaPreview(preview, rgba);
      }
    } else if (_decodedPreview != null) {
      _decodedPreview?.dispose();
      _decodedPreview = null;
      _decodedGeneration = null;
    }
    setState(() {});
  }

  void _decodeRgbaPreview(frb.PreviewResponse preview, Uint8List rgba) {
    final gen = preview.generation;
    ui.decodeImageFromPixels(
      rgba,
      preview.width,
      preview.height,
      ui.PixelFormat.rgba8888,
      (image) {
        if (!mounted || gen != _controller.previewGeneration) {
          image.dispose();
          return;
        }
        _decodedPreview?.dispose();
        setState(() {
          _decodedPreview = image;
          _decodedGeneration = gen;
        });
      },
    );
  }

  @override
  void dispose() {
    WidgetsBinding.instance.removeObserver(this);
    _quickSendSub?.cancel();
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
    _stopForegroundMirrorTimers();
    _notificationMirror.removeListener(_onNotificationFeedChanged);
    _notificationMirror.dispose();
    _widgetMirror.removeListener(_onMirrorChanged);
    _widgetMirror.dispose();
    _mirrorRules.removeListener(_onMirrorChanged);
    if (_ownsMirrorRules) {
      _mirrorRules.dispose();
    }
    _widgetLayouts.removeListener(_onMirrorChanged);
    _widgetLayouts.dispose();
    _tagsSearchController.dispose();
    _decodedPreview?.dispose();
    _decodedPreview = null;
    _decodedBlePreview?.dispose();
    _decodedBlePreview = null;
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

    return StudioShell(
      destination: _destination,
      onDestinationChanged: (next) {
        setState(() => _destination = next);
        if ((next == StudioDestination.widgets ||
                next == StudioDestination.mirror) &&
            _widgetLayouts.defaultBoard.items.isNotEmpty) {
          unawaited(_refreshLayoutPreviews());
        }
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
      body: LayoutBuilder(
        builder: (context, constraints) {
          final isDesktop =
              MediaQuery.sizeOf(context).width >= StudioBreakpoints.desktop;
          return switch (_destination) {
            StudioDestination.studio => _buildStudioView(),
            StudioDestination.tags => _buildTagsView(
              showInlineSearch: MediaQuery.sizeOf(context).width < 920,
            ),
            StudioDestination.widgets => _buildWidgetStudioView(),
            StudioDestination.mirror => isDesktop
                ? _buildNotificationMirrorView()
                : _buildWidgetsAndMirrorView(),
            StudioDestination.presets => _buildPresetsView(),
            StudioDestination.settings => _buildSettingsView(
              wide: constraints.maxWidth >= 820,
            ),
          };
        },
      ),
    );
  }

  Widget _buildDisplayCard(frb_ble.BleDiscoveredTag tag) {
    final selected = _ble.selectedTag;
    final isSelected = selected?.deviceKey == tag.deviceKey;
    final cfg = _ble.cachedConfigFor(tag.deviceKey);
    final isProbingThis = _ble.isProbing && _ble.probingDeviceKey == tag.deviceKey;
    final isUploadingThis = _ble.isUploadingDevice(tag.deviceKey);
    final lastSent = _lastSentPreviews[tag.deviceKey];
    final report = _ble.reportForDevice(tag.deviceKey);
    final matchingReport =
        (report != null && !_dismissedReportJobIds.contains(report.jobId))
            ? report
            : null;
    final activeWire = isSelected && _colorModeWire != 0xFF
        ? _colorModeWire
        : (cfg?.colorSchemeWire ?? 0);

    return DisplayStudioCard(
      key: ValueKey('display_card_${tag.deviceKey}'),
      tag: tag,
      isSelected: isSelected,
      isClaimed: _ble.isClaimed(tag.deviceKey),
      isHeard: _ble.isHeard(tag.deviceKey),
      isLan: _ble.isLanDevice(tag.deviceKey),
      isProbing: isProbingThis,
      isUploadingThis: isUploadingThis,
      anyUploading: isUploadingThis,
      config: cfg,
      lastSentImage: lastSent?.image,
      primedPreviewImage: isSelected ? _decodedBlePreview : null,
      hasPrimedPhoto: isSelected && _intake.selectedBytes != null,
      previewLoading: isSelected && _intake.previewBusy,
      previewError: isSelected ? _intake.previewError : null,
      photoCount: _intake.items.length,
      selectedPhotoIndex: _intake.selectedIndex,
      rotationDeg: _intake.rotationDeg,
      fitMode: _intake.fitMode,
      autoContrast: _intake.autoContrast,
      algorithm: _intake.algorithm,
      selectedDriveMode: isSelected ? _selectedDriveMode : null,
      activeColorSchemeWire: activeWire,
      progress: isUploadingThis ? _ble.progressForDevice(tag.deviceKey) : null,
      report: matchingReport,
      onSelect: () => _ble.selectTag(tag),
      onClaim: () => _ble.claimTag(tag.deviceKey),
      onIgnore: () => _ble.ignoreTag(tag.deviceKey),
      onPickPhoto: () {
        if (!isSelected) {
          _ble.selectTag(tag);
        }
        unawaited(_intake.pickSingle());
      },
      onPickMultiple: () {
        if (!isSelected) {
          _ble.selectTag(tag);
        }
        unawaited(_intake.pickMultiple());
      },
      onRotate: () => unawaited(_intake.rotateClockwise()),
      onToggleFitMode: () => unawaited(
        _intake.setFitMode(_intake.fitMode == 'cover' ? 'contain' : 'cover'),
      ),
      onToggleAutoContrast: (v) => unawaited(_intake.setAutoContrast(v)),
      onAlgorithmChanged: (alg) => unawaited(_intake.setAlgorithm(alg)),
      onDriveModeChanged: (modeIdx) {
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
      },
      onPrevPhoto: () {
        if (_intake.selectedIndex > 0) {
          unawaited(_intake.selectIndex(_intake.selectedIndex - 1));
        }
      },
      onNextPhoto: () {
        if (_intake.selectedIndex + 1 < _intake.items.length) {
          unawaited(_intake.selectIndex(_intake.selectedIndex + 1));
        }
      },
      onSend: () => unawaited(_sendToSelectedTag()),
      onCancelUpload: () =>
          unawaited(_ble.cancelUpload(deviceKey: tag.deviceKey)),
      onDismissReport: () {
        if (report != null) {
          if (report.outcome == 'uncertain') {
            _ble.acknowledgeUncertainUpload(report.deviceKey);
          }
          setState(() => _dismissedReportJobIds.add(report.jobId));
        }
      },
    );
  }

  Widget _buildEmptyDisplaysCard() {
    final scanning = _ble.isScanning;
    return Card(
      child: Padding(
        padding: const EdgeInsets.symmetric(horizontal: 24, vertical: 32),
        child: Column(
          children: [
            Container(
              width: 56,
              height: 56,
              decoration: BoxDecoration(
                color: StudioColors.terracottaSoft,
                borderRadius: BorderRadius.circular(16),
              ),
              child: Icon(
                scanning ? Icons.bluetooth_searching : Icons.cast_connected,
                color: StudioColors.terracotta,
                size: 28,
              ),
            ),
            const SizedBox(height: 16),
            Text(
              scanning
                  ? 'Looking for your displays…'
                  : 'No displays nearby yet',
              textAlign: TextAlign.center,
              style: const TextStyle(
                fontSize: 17,
                fontWeight: FontWeight.w600,
                color: StudioColors.charcoal,
              ),
            ),
            const SizedBox(height: 6),
            Text(
              scanning
                  ? 'Nearby OpenDisplay frames will appear here as soon as they wake.'
                  : 'Make sure your e-paper frame is nearby, then scan to load its screen.',
              textAlign: TextAlign.center,
              style: const TextStyle(
                fontSize: 13,
                color: StudioColors.mutedInk,
              ),
            ),
            const SizedBox(height: 18),
            StudioPrimaryButton(
              label: scanning ? 'Scanning…' : 'Scan for Displays',
              icon: Icons.radar_rounded,
              busy: scanning,
              onPressed: scanning
                  ? null
                  : () => unawaited(
                      _ble.discoverAndPrefetchConfigs(requestPermissions: true),
                    ),
            ),
          ],
        ),
      ),
    );
  }

  Widget _buildIgnoredSection() {
    final ignored = _ble.ignoredTags;
    if (ignored.isEmpty) return const SizedBox.shrink();
    return Padding(
      padding: const EdgeInsets.only(top: 12),
      child: ExpansionTile(
        tilePadding: const EdgeInsets.symmetric(horizontal: 4),
        title: Text(
          'Ignored displays (${ignored.length})',
          style: const TextStyle(
            fontSize: 13,
            fontWeight: FontWeight.w600,
            color: StudioColors.mutedInk,
          ),
        ),
        children: [
          for (final tag in ignored)
            ListTile(
              dense: true,
              contentPadding: const EdgeInsets.symmetric(horizontal: 4),
              title: Text(tag.localName ?? 'OpenDisplay'),
              subtitle: Text(
                tag.deviceKey,
                style: const TextStyle(fontSize: 11),
              ),
              trailing: TextButton(
                onPressed: () => _ble.restoreIgnoredTag(tag.deviceKey),
                child: const Text('Restore'),
              ),
            ),
        ],
      ),
    );
  }

  Widget _buildBottomScanButton() {
    final scanning = _ble.isScanning;
    return Padding(
      padding: const EdgeInsets.only(top: 4, bottom: 8),
      child: Center(
        child: OutlinedButton.icon(
          onPressed: () {
            if (scanning) {
              unawaited(_ble.stopScan());
            } else {
              unawaited(
                _ble.discoverAndPrefetchConfigs(requestPermissions: true),
              );
            }
          },
          icon: scanning
              ? const SizedBox(
                  width: 16,
                  height: 16,
                  child: CircularProgressIndicator(
                    strokeWidth: 2,
                    color: StudioColors.terracotta,
                  ),
                )
              : const Icon(Icons.radar_rounded, size: 18),
          label: Text(scanning ? 'Stop Scan' : 'Scan'),
        ),
      ),
    );
  }

  Widget _buildPermissionOrLinkBanner() {
    if (_ble.status != BleAdapterStatus.permissionDenied &&
        _ble.status != BleAdapterStatus.poweredOff) {
      return const SizedBox.shrink();
    }
    final isPerm = _ble.status == BleAdapterStatus.permissionDenied;
    return Padding(
      padding: const EdgeInsets.only(bottom: 12),
      child: Card(
        color: StudioColors.terracottaSoft,
        child: ListTile(
          leading: Icon(
            isPerm ? Icons.bluetooth_disabled : Icons.bluetooth_searching,
            color: StudioColors.crimsonAccent,
          ),
          title: Text(
            isPerm ? 'Bluetooth permission needed' : 'Bluetooth is turned off',
            style: const TextStyle(fontWeight: FontWeight.w600, fontSize: 14),
          ),
          subtitle: Text(
            isPerm
                ? 'Grant nearby devices permission to scan and send over BLE.'
                : 'Turn on Bluetooth to reach nearby displays, or add a LAN display.',
            style: const TextStyle(fontSize: 12),
          ),
          trailing: TextButton(
            onPressed: () => unawaited(
              _ble.discoverAndPrefetchConfigs(requestPermissions: true),
            ),
            child: Text(isPerm ? 'Grant' : 'Retry'),
          ),
        ),
      ),
    );
  }

  Future<void> _showAddLanDialog() async {
    final added = await showDialog<({String host, int port, String? name})>(
      context: context,
      builder: (_) => const _AddLanDisplayDialog(),
    );
    if (!mounted || added == null) return;
    _ble.addLanEndpoint(
      host: added.host,
      port: added.port,
      name: added.name,
    );
  }

  Widget _buildStudioView() {
    final visible = _ble.visibleTags;

    return RefreshIndicator(
      color: StudioColors.terracotta,
      onRefresh: () =>
          _ble.discoverAndPrefetchConfigs(requestPermissions: true),
      child: ListView(
        key: const ValueKey('studio_view'),
        physics: const AlwaysScrollableScrollPhysics(),
        padding: const EdgeInsets.all(16),
        children: [
          _buildPermissionOrLinkBanner(),
          if (_ble.lastError != null) ...[
            Padding(
              padding: const EdgeInsets.only(bottom: 12),
              child: Text(
                _ble.lastError!,
                style: const TextStyle(
                  fontSize: 12.5,
                  color: StudioColors.crimsonAccent,
                ),
              ),
            ),
          ],
          if (visible.isEmpty)
            _buildEmptyDisplaysCard()
          else ...[
            for (final tag in visible) ...[
              _buildDisplayCard(tag),
              const SizedBox(height: 14),
            ],
            _buildBottomScanButton(),
          ],
          _buildIgnoredSection(),
        ],
      ),
    );
  }

  Widget _buildTagsView({required bool showInlineSearch}) {
    final query = _mocks.searchQuery.trim().toLowerCase();
    final visible = _ble.visibleTags;
    final tags = query.isEmpty
        ? visible
        : visible
              .where(
                (t) =>
                    (t.localName ?? '').toLowerCase().contains(query) ||
                    t.deviceKey.toLowerCase().contains(query),
              )
              .toList(growable: false);

    return RefreshIndicator(
      color: StudioColors.terracotta,
      onRefresh: () =>
          _ble.discoverAndPrefetchConfigs(requestPermissions: true),
      child: ListView(
        key: const ValueKey('tags_view'),
        physics: const AlwaysScrollableScrollPhysics(),
        padding: const EdgeInsets.all(16),
        children: [
          if (showInlineSearch) ...[
            TextField(
              controller: _tagsSearchController,
              onChanged: _mocks.setSearchQuery,
              decoration: const InputDecoration(
                hintText: 'Search your displays...',
                prefixIcon: Icon(Icons.search, size: 18),
              ),
            ),
            const SizedBox(height: 12),
          ],
          _buildPermissionOrLinkBanner(),
          Card(
            color: StudioColors.terracottaSoft,
            child: ListTile(
              leading: CircleAvatar(
                backgroundColor: StudioColors.terracotta,
                child: Icon(
                  _ble.isScanning
                      ? Icons.bluetooth_searching
                      : Icons.bluetooth,
                  color: Colors.white,
                  size: 20,
                ),
              ),
              title: Text(
                _ble.isScanning
                    ? 'Scanning for OpenDisplay Tags...'
                    : 'Add & Claim New Tag',
                style: const TextStyle(fontWeight: FontWeight.w600),
              ),
              subtitle: Text(
                _ble.isScanning
                    ? 'Tap to stop BLE scan (${tags.length} found)'
                    : 'Pair or update a nearby tag · Tap to scan',
                style: const TextStyle(fontSize: 12),
              ),
              trailing: ScanningPulseIndicator(active: _ble.isScanning),
              onTap: _ble.isScanning
                  ? () => unawaited(_ble.stopScan())
                  : () => unawaited(
                      _ble.discoverAndPrefetchConfigs(requestPermissions: true),
                    ),
            ),
          ),
          if (_ble.lastError != null) ...[
            const SizedBox(height: 8),
            Text(
              _ble.lastError!,
              style: const TextStyle(
                fontSize: 12,
                color: StudioColors.crimsonAccent,
              ),
            ),
          ],
          const SizedBox(height: 8),
          Align(
            alignment: Alignment.centerLeft,
            child: OutlinedButton.icon(
              onPressed: () => unawaited(_showAddLanDialog()),
              icon: const Icon(Icons.lan_outlined, size: 17),
              label: const Text('Add LAN Display'),
            ),
          ),
          const SizedBox(height: 12),
          if (tags.isEmpty)
            _buildEmptyDisplaysCard()
          else ...[
            for (final tag in tags) ...[
              _buildDisplayCard(tag),
              const SizedBox(height: 14),
            ],
            _buildBottomScanButton(),
          ],
          _buildIgnoredSection(),
        ],
      ),
    );
  }

  void _clearMirrorPreview({bool onlyNotification = false}) {
    if (onlyNotification && !_lastMirrorPreviewIsNotification) return;
    _mirrorPreviewGeneration++;
    _lastMirrorPreviewPng = null;
    _lastMirrorPreviewLabel = null;
    _lastMirrorPreviewId = null;
    _lastMirrorPreviewWidth = 0;
    _lastMirrorPreviewHeight = 0;
    _lastMirrorPreviewIsNotification = false;
  }

  void _onMirrorChanged() {
    if (!mounted) return;
    // If another engine updated policy (e.g. on resume refresh) and this editor
    // is clean, adopt the committed policy atomically so stale UI state never
    // pairs with a newer store generation (`OD-145` #1a).
    if (_policyHydrated &&
        _pendingPolicySave == null &&
        _mirrorRules.usesRustEngine &&
        _mirrorRules.policyGeneration > 0 &&
        _mirrorRules.policyGeneration != _editorPolicyGeneration) {
      final committed = _mirrorRules.currentPolicy;
      _mocks.hydrateMirrorPolicy(
        notificationsEnabled: committed.notificationsEnabled,
        widgetsEnabled: committed.widgetsEnabled,
        privacyFilter: committed.privacyFilter,
        notify: false,
      );
      _lastSavedPolicy = committed;
      _editorPolicyGeneration = _mirrorRules.policyGeneration;
    }
    setState(() {
      if (!_notificationMirror.accessEnabled) {
        _clearMirrorPreview(onlyNotification: true);
      }
    });
    if (_mirrorRules.isLoaded &&
        !_autoMirrorBusy &&
        !_ble.isUploading &&
        _mocks.mirrorNotificationsEnabled) {
      unawaited(_runDueAutoMirrorRules());
    }
  }

  static String _formatInterval(int seconds) => formatMirrorInterval(seconds);

  Future<void> _openMirrorRuleConfig(
    MirrorRule rule, {
    Uint8List? previewPng,
  }) async {
    final dims = _activeMirrorDimensions();
    final aspect = (dims.width / dims.height.clamp(1, 10000)).clamp(0.6, 2.6);
    Uint8List? effectivePreview = previewPng;
    if (effectivePreview == null && rule.kind == MirrorRuleKind.notification) {
      final match = CapturedNotification.selectBestForPackage(
        _notificationMirror.notifications,
        rule.sourceId,
      );
      if (match != null) {
        effectivePreview = _notifCardPreviews[_notifPreviewCacheKey(match)];
      }
    }
    final targets = [
      for (final t in _ble.visibleTags)
        MirrorRuleTargetOption(
          deviceKey: t.deviceKey,
          friendlyName:
              _ble.cachedConfigFor(t.deviceKey)?.friendlyName ??
              ((t.localName ?? '').isNotEmpty ? t.localName! : t.deviceKey),
        ),
    ];
    final updated = await showMirrorRuleConfigSheet(
      context: context,
      rule: rule,
      targets: targets,
      previewPng: effectivePreview,
      loadPreview: effectivePreview != null
          ? null
          : () => _renderRulePreviewOnDemand(rule),
      previewAspectRatio: aspect,
    );
    if (updated == null || !mounted) return;
    await _mirrorRules.upsert(updated);
    _scheduleMirrorWork(const Duration(milliseconds: 500));
  }

  Future<Uint8List?> _renderRulePreviewOnDemand(MirrorRule rule) async {
    final dims = _activeMirrorDimensions();
    if (rule.kind == MirrorRuleKind.notification) {
      var match = CapturedNotification.selectBestForPackage(
        _notificationMirror.notifications,
        rule.sourceId,
      );
      if (match == null && _notificationMirror.accessEnabled) {
        await _notificationMirror.refresh();
        if (!mounted) return null;
        match = CapturedNotification.selectBestForPackage(
          _notificationMirror.notifications,
          rule.sourceId,
        );
      }
      if (match == null) return null;
      final filter = mostRestrictivePrivacy(
        _mocks.privacyFilter,
        rule.privacyFilter,
      );
      NotificationAssets? assets;
      if (filter == MirrorPrivacyFilter.full &&
          (match.hasVisuals || match.hasLargeIcon)) {
        assets = await _notificationMirror.getAssets(match.key);
      }
      final png = await renderNotificationCardPng(
        match,
        width: dims.width,
        height: dims.height,
        privacyFilter: filter,
        assets: assets,
      );
      if (mounted) {
        final cacheKey = _notifPreviewCacheKey(match);
        setState(() {
          _notifCardPreviews[cacheKey] = png;
        });
      }
      return png;
    }
    if (rule.kind == MirrorRuleKind.widget) {
      final wid = int.tryParse(rule.sourceId);
      if (wid == null) return null;
      final metrics = _activeDisplayMetrics();
      return _widgetMirror.captureSnapshot(
        appWidgetId: wid,
        width: dims.width,
        height: dims.height,
        targetDensity: metrics.effectiveDensity,
      );
    }
    if (rule.kind == MirrorRuleKind.layout) {
      final board = _widgetLayouts.boardForId(rule.sourceId);
      if (board == null || board.items.isEmpty) return null;
      if (_layoutItemPreviews.isEmpty) {
        await _refreshLayoutPreviews();
      }
      if (_layoutItemPreviews.isEmpty) return null;
      return composeLayoutPng(
        board,
        width: dims.width,
        height: dims.height,
        itemPngs: _layoutItemPreviews,
      );
    }
    return null;
  }

  Future<void> _toggleNotificationAutoRule(
    CapturedNotification item,
    bool enable,
  ) async {
    final id = MirrorRule.notificationId(item.packageName);
    if (!enable) {
      await _mirrorRules.setEnabled(id, false);
      return;
    }
    final existing = _mirrorRules.ruleForId(id);
    final seedTargets = existing != null && existing.targetDeviceKeys.isNotEmpty
        ? existing.targetDeviceKeys
        : (_ble.selectedTag != null
              ? [_ble.selectedTag!.deviceKey]
              : const <String>[]);
    if (seedTargets.isEmpty) {
      _showSnack('Select a target e-paper tag first');
      return;
    }
    final rule = (existing ??
            MirrorRule(
              id: id,
              kind: MirrorRuleKind.notification,
              sourceId: item.packageName,
              label: item.appLabel,
              targetDeviceKeys: seedTargets,
              minIntervalSeconds: 60,
              privacyFilter: _mocks.privacyFilter,
              autoContrast: false,
            ))
        .copyWith(
          label: item.appLabel,
          targetDeviceKeys: seedTargets,
          enabled: true,
          privacyFilter: _mocks.privacyFilter,
        );
    await _mirrorRules.upsert(rule);
    _showSnack(
      'Auto-updating ${item.appLabel} → ${rule.targetDeviceKeys.length} tag(s) every ${_formatInterval(rule.minIntervalSeconds)}',
    );
    unawaited(_runDueAutoMirrorRules());
  }

  Future<void> _toggleWidgetAutoRule(
    BoundAndroidWidget bound,
    bool enable,
  ) async {
    final id = MirrorRule.widgetId(bound.appWidgetId);
    if (!enable) {
      await _mirrorRules.setEnabled(id, false);
      return;
    }
    final existing = _mirrorRules.ruleForId(id);
    final seedTargets = existing != null && existing.targetDeviceKeys.isNotEmpty
        ? existing.targetDeviceKeys
        : (_ble.selectedTag != null
              ? [_ble.selectedTag!.deviceKey]
              : const <String>[]);
    if (seedTargets.isEmpty) {
      _showSnack('Select a target e-paper tag first');
      return;
    }
    final rule = (existing ??
            MirrorRule(
              id: id,
              kind: MirrorRuleKind.widget,
              sourceId: bound.appWidgetId.toString(),
              label: bound.label,
              targetDeviceKeys: seedTargets,
              minIntervalSeconds: 300,
              autoContrast: false,
            ))
        .copyWith(
          label: bound.label,
          targetDeviceKeys: seedTargets,
          enabled: true,
        );
    await _mirrorRules.upsert(rule);
    _showSnack(
      'Auto-updating ${bound.label} → ${rule.targetDeviceKeys.length} tag(s) every ${_formatInterval(rule.minIntervalSeconds)}',
    );
    unawaited(_runDueAutoMirrorRules());
  }

  void _onNotificationFeedChanged() {
    if (!mounted) return;
    setState(() {});
    // Compare contentFingerprint (ignoring sbn.postTime bumps) so identical
    // ongoing refreshes never trigger renders or mirror flushes.
    final sig = _notificationMirror.notifications
        .map(
          (n) => n.contentFingerprint.isNotEmpty
              ? '${n.key}:${n.contentFingerprint}'
              : '${n.key}:${n.title}:${n.text}',
        )
        .join('|');
    if (sig == _lastNotifSnapshotSig) return;
    _lastNotifSnapshotSig = sig;

    // Auto-refresh any layout items backed by updated notifications.
    final board = _widgetLayouts.defaultBoard;
    for (final item in board.items) {
      if (item.kind == LayoutItemKind.notification) {
        unawaited(_refreshSingleLayoutItem(item));
      }
    }

    // Record per-package events ONLY for packages whose notification snapshot
    // actually changed (or disappeared), avoiding false demand on unrelated
    // feed updates (`OD-145` #3).
    final nowMs = DateTime.now().millisecondsSinceEpoch;
    final nextSigByPackage = <String, String>{};
    for (final n in _notificationMirror.notifications) {
      final itemSig = n.contentFingerprint.isNotEmpty
          ? '${n.key}:${n.contentFingerprint}'
          : '${n.key}:${n.title}:${n.text}';
      final prev = nextSigByPackage[n.packageName];
      nextSigByPackage[n.packageName] =
          prev == null ? itemSig : '$prev|$itemSig';
    }
    final changedPackages = <String>{};
    for (final entry in nextSigByPackage.entries) {
      if (_lastNotifSigByPackage[entry.key] != entry.value) {
        changedPackages.add(entry.key);
      }
    }
    for (final prevPkg in _lastNotifSigByPackage.keys) {
      if (!nextSigByPackage.containsKey(prevPkg)) {
        changedPackages.add(prevPkg);
      }
    }
    _lastNotifSigByPackage = nextSigByPackage;

    if (_mirrorRules.usesRustEngine) {
      for (final pkg in changedPackages) {
        final hasRule = _mirrorRules.rules.any(
          (r) =>
              r.enabled &&
              ((r.kind == MirrorRuleKind.notification && r.sourceId == pkg) ||
                  (r.kind == MirrorRuleKind.layout &&
                      (_widgetLayouts
                              .boardForId(r.sourceId)
                              ?.items
                              .any(
                                (it) =>
                                    it.kind == LayoutItemKind.notification &&
                                    it.sourceId == pkg,
                              ) ??
                          false))),
        );
        if (hasRule) {
          unawaited(_mirrorRules.recordPackageEvent(pkg));
        }
      }
    } else {
      for (final rule in _mirrorRules.rules) {
        if (!rule.enabled || rule.kind != MirrorRuleKind.notification) continue;
        if (!changedPackages.contains(rule.sourceId)) continue;
        final cooling = [
          for (final key in rule.targetDeviceKeys)
            if (rule.remainingCooldownMs(key, nowMs) > 0) key,
        ];
        if (cooling.isNotEmpty) {
          unawaited(_mirrorRules.markPending(rule.id, cooling));
        }
      }
    }

    // Coalesce rapid updates cleanly through the single serialized timer.
    _scheduleMirrorWork(const Duration(milliseconds: 1200));
  }

  static const MethodChannel _deviceStoreChannel = MethodChannel(
    'org.opendisplay.studio/device_store',
  );

  Future<void> _refreshBgMirrorStatus() async {
    try {
      final raw = await _deviceStoreChannel.invokeMethod<Map<Object?, Object?>>(
        'getBackgroundMirrorStatus',
      );
      if (!mounted || raw == null) return;
      setState(() {
        _bgMirrorStatus = {
          for (final entry in raw.entries)
            if (entry.key is String) entry.key as String: entry.value,
        };
      });
    } on MissingPluginException {
      // Non-Android / unit test host.
    } on PlatformException {
      // Ignore on unsupported host.
    }
  }

  Future<void> _triggerBackgroundMirrorNow() async {
    if (_ble.isUploading || _autoMirrorBusy) {
      _showSnack('Transfer already in progress');
      return;
    }
    final enabled = _mirrorRules.rules.where(
      (r) => r.enabled && r.targetDeviceKeys.isNotEmpty,
    );
    if (enabled.isEmpty) {
      _showSnack('No enabled auto-mirror rules');
      return;
    }
    _showSnack('Sending enabled mirror rules now…');
    await _runDueAutoMirrorRules(force: true);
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

  Future<void> _refreshSingleLayoutItem(WidgetLayoutItem item) async {
    final gen = ++_layoutPreviewSeq;
    _layoutItemPreviewGen[item.id] = gen;
    final metrics = _activeDisplayMetrics();
    final rect = item.pixelRect(metrics.panelWidth, metrics.panelHeight);
    Uint8List? snap;
    if (item.kind == LayoutItemKind.widget) {
      final wid = int.tryParse(item.sourceId);
      if (wid == null) return;
      snap = await _widgetMirror.captureSnapshot(
        appWidgetId: wid,
        width: rect.width,
        height: rect.height,
        scaleFactor: item.scaleFactor,
        targetDensity: metrics.effectiveDensity,
      );
    } else {
      final match = CapturedNotification.selectBestForPackage(
        _notificationMirror.notifications,
        item.sourceId,
      );
      if (match == null) return;
      NotificationAssets? assets;
      if (item.privacyFilter == MirrorPrivacyFilter.full &&
          (match.hasVisuals || match.hasLargeIcon)) {
        assets = await _notificationMirror.getAssets(match.key);
      }
      snap = await renderNotificationCardPng(
        match,
        width: rect.width,
        height: rect.height,
        privacyFilter: item.privacyFilter,
        assets: assets,
      );
    }
    if (!mounted || snap == null || snap.isEmpty) return;
    if (_layoutItemPreviewGen[item.id] != gen) return;
    setState(() {
      _layoutItemPreviews[item.id] = snap!;
    });
  }

  Future<Uint8List?> _renderLayoutPng(
    WidgetLayoutBoard board, {
    required int width,
    required int height,
    bool updatePreviewCache = false,
  }) async {
    if (board.items.isEmpty) return null;
    final metrics = _activeDisplayMetrics();
    final itemPngs = <String, Uint8List>{};
    for (final item in board.items) {
      final rect = item.pixelRect(width, height);
      Uint8List? snap;
      if (item.kind == LayoutItemKind.widget) {
        final wid = int.tryParse(item.sourceId);
        if (wid == null) continue;
        snap = await _widgetMirror.captureSnapshot(
          appWidgetId: wid,
          width: rect.width,
          height: rect.height,
          scaleFactor: item.scaleFactor,
          targetDensity: metrics.effectiveDensity,
        );
      } else {
        final match = CapturedNotification.selectBestForPackage(
          _notificationMirror.notifications,
          item.sourceId,
        );
        if (match == null) continue;
        NotificationAssets? assets;
        if (item.privacyFilter == MirrorPrivacyFilter.full &&
            (match.hasVisuals || match.hasLargeIcon)) {
          assets = await _notificationMirror.getAssets(match.key);
        }
        snap = await renderNotificationCardPng(
          match,
          width: rect.width,
          height: rect.height,
          privacyFilter: item.privacyFilter,
          assets: assets,
        );
      }
      if (snap != null && snap.isNotEmpty) {
        itemPngs[item.id] = snap;
      }
    }
    if (updatePreviewCache && mounted) {
      setState(() {
        _layoutItemPreviews
          ..clear()
          ..addAll(itemPngs);
      });
    }
    if (itemPngs.isEmpty) return null;
    return composeLayoutPng(
      board,
      width: width,
      height: height,
      itemPngs: itemPngs,
    );
  }

  Future<void> _refreshLayoutPreviews() async {
    if (_layoutRefreshing) return;
    setState(() => _layoutRefreshing = true);
    try {
      final dims = _activeMirrorDimensions();
      await _renderLayoutPng(
        _widgetLayouts.defaultBoard,
        width: dims.width,
        height: dims.height,
        updatePreviewCache: true,
      );
    } finally {
      if (mounted) {
        setState(() => _layoutRefreshing = false);
      }
    }
  }

  Future<void> _addWidgetToLayout() async {
    final bound = _widgetMirror.boundWidgets;
    if (bound.isEmpty) {
      await _pickAndBindAndroidWidget();
      return;
    }
    final picked = await showDialog<BoundAndroidWidget>(
      context: context,
      builder: (ctx) => SimpleDialog(
        title: const Text('Add Widget to Layout'),
        children: [
          for (final w in bound)
            SimpleDialogOption(
              onPressed: () => Navigator.of(ctx).pop(w),
              child: Text(w.label),
            ),
          SimpleDialogOption(
            onPressed: () {
              Navigator.of(ctx).pop();
              unawaited(_pickAndBindAndroidWidget());
            },
            child: const Text(
              '+ Bind another Android widget…',
              style: TextStyle(color: StudioColors.terracotta),
            ),
          ),
        ],
      ),
    );
    if (picked == null) return;
    final board = _widgetLayouts.defaultBoard;
    final offset = (board.items.length * 0.08).clamp(0.0, 0.45);
    final item = WidgetLayoutItem(
      id: 'w-${picked.appWidgetId}-${DateTime.now().millisecondsSinceEpoch}',
      kind: LayoutItemKind.widget,
      sourceId: picked.appWidgetId.toString(),
      label: picked.label,
      x: offset,
      y: offset,
      w: 0.5,
      h: 0.5,
    );
    await _saveLayoutBoard(board.upsertItem(item));
    unawaited(_refreshLayoutPreviews());
  }

  Future<WidgetLayoutBoard?> _saveLayoutBoard(WidgetLayoutBoard board) async {
    // When backed by Rust (`OD-145`), saveBoard commits board geometry, item
    // privacy filters, notification dependencies, and board_generation in ONE
    // atomic write inside mirror_state_v1.json with optimistic concurrency.
    try {
      return await _widgetLayouts.saveBoard(board);
    } catch (_) {
      if (mounted) {
        await _widgetLayouts.load();
      }
      return null;
    }
  }

  Future<void> _addNotificationToLayout() async {
    final notifs = _notificationMirror.notifications;
    if (notifs.isEmpty) {
      _showSnack('No captured notifications yet');
      return;
    }
    final picked = await showDialog<CapturedNotification>(
      context: context,
      builder: (ctx) => SimpleDialog(
        title: const Text('Add Notification to Layout'),
        children: [
          for (final n in notifs)
            SimpleDialogOption(
              onPressed: () => Navigator.of(ctx).pop(n),
              child: Text(
                n.title.isNotEmpty ? '${n.appLabel}: ${n.title}' : n.appLabel,
                maxLines: 1,
                overflow: TextOverflow.ellipsis,
              ),
            ),
        ],
      ),
    );
    if (picked == null) return;
    final board = _widgetLayouts.defaultBoard;
    final offset = (board.items.length * 0.08).clamp(0.0, 0.45);
    final item = WidgetLayoutItem(
      id: 'n-${picked.packageName}-${DateTime.now().millisecondsSinceEpoch}',
      kind: LayoutItemKind.notification,
      sourceId: picked.packageName,
      label: picked.appLabel,
      x: offset,
      y: offset,
      w: 0.6,
      h: 0.45,
      privacyFilter: _mocks.privacyFilter,
    );
    await _saveLayoutBoard(board.upsertItem(item));
    unawaited(_refreshLayoutPreviews());
  }

  Future<void> _sendComposedLayout() async {
    final dims = _activeMirrorDimensions();
    final png = await _renderLayoutPng(
      _widgetLayouts.defaultBoard,
      width: dims.width,
      height: dims.height,
      updatePreviewCache: true,
    );
    if (!mounted || png == null || png.isEmpty) {
      _showSnack('Could not render layout items');
      return;
    }
    setState(() {
      _lastMirrorPreviewPng = png;
      _lastMirrorPreviewLabel = 'Composed Layout';
      _lastMirrorPreviewId = 'layout-${DateTime.now().millisecondsSinceEpoch}';
      _lastMirrorPreviewWidth = dims.width;
      _lastMirrorPreviewHeight = dims.height;
      _lastMirrorPreviewIsNotification = false;
    });
    _showSnack('Composed layout ready (${dims.width}×${dims.height} px)');
  }

  Future<void> _toggleLayoutAutoRule(bool enable) async {
    final board = _widgetLayouts.defaultBoard;
    final id = MirrorRule.layoutId(board.id);
    if (!enable) {
      await _mirrorRules.setEnabled(id, false);
      return;
    }
    final existing = _mirrorRules.ruleForId(id);
    final seedTargets = existing != null && existing.targetDeviceKeys.isNotEmpty
        ? existing.targetDeviceKeys
        : (_ble.selectedTag != null
              ? [_ble.selectedTag!.deviceKey]
              : const <String>[]);
    if (seedTargets.isEmpty) {
      _showSnack('Select a target e-paper tag first');
      return;
    }
    final rule = (existing ??
            MirrorRule(
              id: id,
              kind: MirrorRuleKind.layout,
              sourceId: board.id,
              label: board.name,
              targetDeviceKeys: seedTargets,
              minIntervalSeconds: 300,
              autoContrast: false,
            ))
        .copyWith(
          label: board.name,
          targetDeviceKeys: seedTargets,
          enabled: true,
        );
    await _widgetLayouts.saveBoard(board);
    await _mirrorRules.upsert(rule);
    _showSnack(
      'Auto-updating layout → ${rule.targetDeviceKeys.length} tag(s) every ${_formatInterval(rule.minIntervalSeconds)}',
    );
  }

  Widget _buildWidgetLayoutEditorCard() {
    final board = _widgetLayouts.defaultBoard;
    final metrics = _activeDisplayMetrics();
    final layoutRule = _mirrorRules.ruleForId(MirrorRule.layoutId(board.id));
    return Padding(
      padding: const EdgeInsets.only(bottom: 12),
      child: WidgetLayoutEditorCard(
        board: board,
        panelWidth: metrics.panelWidth,
        panelHeight: metrics.panelHeight,
        metrics: metrics,
        itemPreviews: _layoutItemPreviews,
        isRefreshing: _layoutRefreshing,
        onBoardChanged: (next) => unawaited(_saveLayoutBoard(next)),
        onCommitBoard: _saveLayoutBoard,
        onItemResized: (item) => unawaited(_refreshSingleLayoutItem(item)),
        onAddWidget: () => unawaited(_addWidgetToLayout()),
        onAddNotification: () => unawaited(_addNotificationToLayout()),
        onRefreshPreviews: () => unawaited(_refreshLayoutPreviews()),
        onSendLayout: () => unawaited(_sendComposedLayout()),
        autoRuleEnabled: layoutRule?.enabled ?? false,
        onToggleAutoRule: (v) => unawaited(_toggleLayoutAutoRule(v)),
      ),
    );
  }

  Future<void> _runDueAutoMirrorRules({bool force = false}) async {
    if (_autoMirrorBusy || !mounted) return;
    if (!force && (!_policyHydrated || !_mirrorRules.isLoaded)) return;
    _autoMirrorBusy = true;
    try {
      final dispatcher = MirrorDispatcher(
        ble: _ble,
        ruleStore: _mirrorRules,
        layoutStore: _widgetLayouts,
        globalPrivacyFilter: _mocks.privacyFilter,
        notificationsEnabled:
            _mocks.mirrorNotificationsEnabled &&
            _notificationMirror.accessEnabled,
        widgetsEnabled: _mocks.widgetMirrorEnabled,
        getLivePolicy: _currentMirrorPolicy,
        getCapturedNotifications: () async => _notificationMirror.notifications,
        getNotificationAssets: _notificationMirror.getAssets,
        captureWidgetSnapshot: _widgetMirror.captureSnapshot,
      );
      final report = await dispatcher.dispatchDue(
        force: force,
        trigger: force ? 'manual_mirror_now' : 'auto_mirror',
        shouldContinue: () => mounted && _isForeground,
      );
      final nextDelay = report.nextPendingDelayMs;
      if (nextDelay != null && mounted) {
        _scheduleMirrorWork(Duration(milliseconds: nextDelay + 250));
      } else if (mounted &&
          _mirrorRules.rules.any(
            (r) =>
                r.enabled &&
                (r.kind == MirrorRuleKind.widget ||
                    r.kind == MirrorRuleKind.layout),
          )) {
        // Widgets/layouts don't emit push events, so re-check them periodically.
        _scheduleMirrorWork(const Duration(seconds: 60));
      }
      if (force && mounted) {
        _showSnack(
          report.sent > 0
              ? 'Sent ${report.sent} mirror update(s)'
              : 'No matching content to send',
        );
      }
    } finally {
      _autoMirrorBusy = false;
    }
  }

  Widget _buildSavedMirrorRulesCard() {
    final rules = _mirrorRules.rules;
    if (rules.isEmpty) return const SizedBox.shrink();
    return Padding(
      padding: const EdgeInsets.only(bottom: 12),
      child: StudioCardSection(
        title: 'Saved Auto-Mirror Rules',
        subtitle: 'Remembered across restarts with per-target debounce',
        child: Column(
          children: [
            for (final rule in rules) ...[
              Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  Row(
                    children: [
                      Icon(
                        switch (rule.kind) {
                          MirrorRuleKind.notification =>
                            Icons.notifications_active_outlined,
                          MirrorRuleKind.layout => Icons.dashboard_outlined,
                          MirrorRuleKind.widget => Icons.widgets_outlined,
                        },
                        size: 18,
                        color: rule.enabled
                            ? StudioColors.terracotta
                            : StudioColors.mutedInk,
                      ),
                      const SizedBox(width: 8),
                      Expanded(
                        child: Column(
                          crossAxisAlignment: CrossAxisAlignment.start,
                          children: [
                            Text(
                              rule.label,
                              style: const TextStyle(
                                fontSize: 13,
                                fontWeight: FontWeight.w600,
                              ),
                            ),
                            Text(
                              '${rule.targetDeviceKeys.length} tag(s) · ${formatRuleStatusLine(rule)}',
                              style: const TextStyle(
                                fontSize: 11,
                                color: StudioColors.mutedInk,
                              ),
                            ),
                          ],
                        ),
                      ),
                      IconButton(
                        tooltip: 'Configure rule',
                        icon: const Icon(Icons.tune, size: 18),
                        onPressed: () =>
                            unawaited(_openMirrorRuleConfig(rule)),
                      ),
                      Switch(
                        value: rule.enabled,
                        onChanged: (v) =>
                            unawaited(_mirrorRules.setEnabled(rule.id, v)),
                      ),
                      IconButton(
                        tooltip: 'Delete rule',
                        icon: const Icon(Icons.close, size: 16),
                        onPressed: () =>
                            unawaited(_mirrorRules.remove(rule.id)),
                      ),
                    ],
                  ),
                ],
              ),
              if (rule != rules.last) const Divider(height: 12),
            ],
            const Divider(height: 16),
            Row(
              children: [
                const Icon(
                  Icons.bolt_outlined,
                  size: 16,
                  color: StudioColors.mutedInk,
                ),
                const SizedBox(width: 6),
                Expanded(
                  child: Text(
                    _bgMirrorStatus['periodicScheduled'] == true
                        ? 'Screen-off background sync active · ${_bgMirrorStatus['lastStatus'] ?? 'idle'}'
                        : 'Screen-off background sync idle',
                    style: const TextStyle(
                      fontSize: 11,
                      color: StudioColors.mutedInk,
                    ),
                  ),
                ),
                TextButton(
                  onPressed: () => unawaited(_triggerBackgroundMirrorNow()),
                  child: const Text('Run Now', style: TextStyle(fontSize: 11)),
                ),
              ],
            ),
          ],
        ),
      ),
    );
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

  Future<void> _previewCapturedNotification(
    CapturedNotification notification,
  ) async {
    final gen = ++_mirrorPreviewGeneration;
    final dims = _activeMirrorDimensions();
    final filter = _mocks.privacyFilter;
    try {
      NotificationAssets? assets;
      if (filter == MirrorPrivacyFilter.full &&
          (notification.hasVisuals || notification.hasLargeIcon)) {
        assets = await _notificationMirror.getAssets(notification.key);
        if (!mounted || gen != _mirrorPreviewGeneration) return;
      }
      final png = await renderNotificationCardPng(
        notification,
        width: dims.width,
        height: dims.height,
        privacyFilter: filter,
        assets: assets,
      );
      if (!mounted || gen != _mirrorPreviewGeneration) return;
      setState(() {
        _lastMirrorPreviewPng = png;
        _lastMirrorPreviewLabel = '${notification.appLabel} notification';
        _lastMirrorPreviewId =
            'notif-${notification.key.hashCode}-${notification.postTimeMs}';
        _lastMirrorPreviewWidth = dims.width;
        _lastMirrorPreviewHeight = dims.height;
        _lastMirrorPreviewIsNotification = true;
      });
      _showSnack('Preview updated for ${notification.appLabel}');
    } catch (err) {
      if (!mounted || gen != _mirrorPreviewGeneration) return;
      _showSnack('Failed to render notification: $err');
    }
  }

  Future<void> _pickAndBindAndroidWidget() async {
    final providers = await _widgetMirror.listInstalledWidgets();
    if (!mounted) return;
    if (providers.isEmpty && _widgetMirror.lastError != null) {
      _showSnack('Unable to list widgets: ${_widgetMirror.lastError}');
      return;
    }
    if (providers.isEmpty) {
      final added = await _widgetMirror.pickAndBindWidget();
      if (added != null) {
        _showSnack('Added widget: ${added.label}');
      } else if (_widgetMirror.lastError != null) {
        _showSnack('Widget picker failed: ${_widgetMirror.lastError}');
      }
      return;
    }

    final selectedProvider = await showModalBottomSheet<String?>(
      context: context,
      isScrollControlled: true,
      builder: (ctx) {
        var query = '';
        return StatefulBuilder(
          builder: (ctx, setSheetState) {
            final needle = query.trim().toLowerCase();
            final filtered = needle.isEmpty
                ? providers
                : providers
                      .where(
                        (p) =>
                            p.label.toLowerCase().contains(needle) ||
                            p.packageName.toLowerCase().contains(needle),
                      )
                      .toList(growable: false);
            final maxHeight = (MediaQuery.sizeOf(ctx).height -
                    MediaQuery.viewInsetsOf(ctx).bottom -
                    16)
                .clamp(120.0, 460.0);
            return SafeArea(
              child: Padding(
                padding: EdgeInsets.only(
                  bottom: MediaQuery.viewInsetsOf(ctx).bottom,
                ),
                child: ConstrainedBox(
                  constraints: BoxConstraints(maxHeight: maxHeight),
                  child: SingleChildScrollView(
                    child: Column(
                      mainAxisSize: MainAxisSize.min,
                      crossAxisAlignment: CrossAxisAlignment.start,
                      children: [
                        Padding(
                          padding: const EdgeInsets.fromLTRB(16, 12, 16, 6),
                          child: Row(
                            children: [
                              const Expanded(
                                child: Text(
                                  'Choose Android Widget',
                                  style: TextStyle(
                                    fontSize: 16,
                                    fontWeight: FontWeight.w700,
                                  ),
                                ),
                              ),
                              TextButton(
                                onPressed: () => Navigator.of(ctx).pop(''),
                                child: const Text('System picker'),
                              ),
                            ],
                          ),
                        ),
                        Padding(
                          padding: const EdgeInsets.fromLTRB(16, 0, 16, 8),
                          child: TextField(
                            decoration: const InputDecoration(
                              hintText: 'Search widgets or apps…',
                              prefixIcon: Icon(Icons.search, size: 20),
                              isDense: true,
                              border: OutlineInputBorder(),
                            ),
                            onChanged: (v) => setSheetState(() => query = v),
                          ),
                        ),
                        const Divider(height: 1),
                        if (filtered.isEmpty)
                          const Padding(
                            padding: EdgeInsets.all(24),
                            child: Center(
                              child: Text(
                                'No matching widgets found',
                                style: TextStyle(color: StudioColors.mutedInk),
                              ),
                            ),
                          )
                        else
                          ListView.separated(
                            shrinkWrap: true,
                            physics: const NeverScrollableScrollPhysics(),
                            itemCount: filtered.length,
                            separatorBuilder: (_, _) =>
                                const Divider(height: 1),
                            itemBuilder: (_, index) {
                              final p = filtered[index];
                              return ListTile(
                                leading: const Icon(
                                  Icons.widgets_outlined,
                                  color: StudioColors.terracotta,
                                ),
                                title: Text(p.label),
                                subtitle: Text(
                                  '${p.packageName} · ${p.minWidth}×${p.minHeight} dp',
                                  maxLines: 1,
                                  overflow: TextOverflow.ellipsis,
                                ),
                                onTap: () =>
                                    Navigator.of(ctx).pop(p.provider),
                              );
                            },
                          ),
                      ],
                    ),
                  ),
                ),
              ),
            );
          },
        );
      },
    );
    if (selectedProvider == null || !mounted) return;
    final added = await _widgetMirror.pickAndBindWidget(
      provider: selectedProvider.isEmpty ? null : selectedProvider,
    );
    if (added != null) {
      _showSnack('Added widget: ${added.label}');
    } else if (_widgetMirror.lastError != null) {
      _showSnack('Widget bind failed: ${_widgetMirror.lastError}');
    }
  }

  Future<void> _snapshotAndroidWidget(BoundAndroidWidget bound) async {
    final gen = ++_mirrorPreviewGeneration;
    final metrics = _activeDisplayMetrics();
    final png = await _widgetMirror.captureSnapshot(
      appWidgetId: bound.appWidgetId,
      width: metrics.panelWidth,
      height: metrics.panelHeight,
      targetDensity: metrics.effectiveDensity,
    );
    if (!mounted || gen != _mirrorPreviewGeneration) return;
    if (png == null || png.isEmpty) {
      final reason = _widgetMirror.lastError;
      _showSnack(
        reason == null
            ? 'Could not snapshot ${bound.label}'
            : 'Snapshot failed: $reason',
      );
      return;
    }
    setState(() {
      _lastMirrorPreviewPng = png;
      _lastMirrorPreviewLabel = '${bound.label} snapshot';
      _lastMirrorPreviewId = 'widget-${bound.appWidgetId}';
      _lastMirrorPreviewWidth = metrics.panelWidth;
      _lastMirrorPreviewHeight = metrics.panelHeight;
      _lastMirrorPreviewIsNotification = false;
    });
    _showSnack('Snapshot updated for ${bound.label}');
  }

  Future<void> _openMirrorPreviewInStudio() async {
    final png = _lastMirrorPreviewPng;
    final id = _lastMirrorPreviewId;
    if (png == null || id == null) return;
    // Apply the exact same MirrorRenderProfile used by foreground/background
    // auto-mirror so manual Studio sends and automated refreshes match identically.
    await _intake.setFitMode(MirrorRenderProfile.fitMode);
    await _intake.setAlgorithm(MirrorRenderProfile.algorithm);
    await _intake.setAutoContrast(MirrorRenderProfile.autoContrast);
    await _intake.loadInMemoryImage(png, id: id);
    if (mounted) {
      setState(() => _destination = StudioDestination.studio);
    }
  }

  Widget _buildInlineMirrorPreviewCard() {
    final png = _lastMirrorPreviewPng;
    if (png == null) return const SizedBox.shrink();
    final capW = _lastMirrorPreviewWidth;
    final capH = _lastMirrorPreviewHeight;
    return Padding(
      padding: const EdgeInsets.only(bottom: 12),
      child: StudioCardSection(
        title: _lastMirrorPreviewLabel ?? 'Live Preview',
        subtitle: capW > 0 && capH > 0
            ? 'Rendered at $capW×$capH px'
            : 'Draft preview',
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.stretch,
          children: [
            ClipRRect(
              borderRadius: BorderRadius.circular(10),
              child: Container(
                decoration: BoxDecoration(
                  color: Colors.white,
                  border: Border.all(color: StudioColors.hairline),
                  borderRadius: BorderRadius.circular(10),
                ),
                child: Image.memory(
                  png,
                  fit: BoxFit.contain,
                  height: 180,
                  cacheWidth: 600,
                  gaplessPlayback: true,
                ),
              ),
            ),
            const SizedBox(height: 10),
            Row(
              children: [
                Expanded(
                  child: FilledButton.icon(
                    onPressed: () => unawaited(_openMirrorPreviewInStudio()),
                    icon: const Icon(Icons.send_outlined, size: 18),
                    label: const Text('Open in Studio'),
                  ),
                ),
                const SizedBox(width: 8),
                OutlinedButton(
                  onPressed: () {
                    setState(() => _clearMirrorPreview());
                  },
                  child: const Text('Clear'),
                ),
              ],
            ),
          ],
        ),
      ),
    );
  }

  String _notifPreviewCacheKey(CapturedNotification item) {
    final dims = _activeMirrorDimensions();
    final filter = _mocks.privacyFilter;
    return '${item.key}:${item.postTimeMs}:${filter.name}:${dims.width}x${dims.height}';
  }

  void _ensureNotifCardPreview(CapturedNotification item) {
    final cacheKey = _notifPreviewCacheKey(item);
    if (_notifCardPreviews.containsKey(cacheKey) ||
        _notifCardLoading.contains(cacheKey)) {
      return;
    }
    _notifCardLoading.add(cacheKey);
    unawaited(() async {
      try {
        final dims = _activeMirrorDimensions();
        final filter = _mocks.privacyFilter;
        NotificationAssets? assets;
        if (filter == MirrorPrivacyFilter.full &&
            (item.hasVisuals || item.hasLargeIcon)) {
          assets = await _notificationMirror.getAssets(item.key);
        }
        final png = await renderNotificationCardPng(
          item,
          width: dims.width,
          height: dims.height,
          privacyFilter: filter,
          assets: assets,
        );
        if (!mounted) return;
        setState(() {
          _notifCardPreviews[cacheKey] = png;
        });
      } catch (_) {
        // Ignore transient render failure for one notification.
      } finally {
        _notifCardLoading.remove(cacheKey);
      }
    }());
  }

  List<CapturedNotification> _dedupedCapturedNotifications() {
    final seenPackages = <String>{};
    final out = <CapturedNotification>[];
    for (final n in _notificationMirror.notifications) {
      if (!seenPackages.add(n.packageName)) continue;
      final best = CapturedNotification.selectBestForPackage(
        _notificationMirror.notifications,
        n.packageName,
      );
      if (best != null) out.add(best);
    }
    return out;
  }

  Widget _buildNotificationMirrorSection() {
    final captured = _dedupedCapturedNotifications();
    return Column(
      children: [
        StudioCardSection(
          title: 'Mirror Notifications',
          subtitle: 'Show incoming phone alerts on your selected tag',
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              SwitchListTile(
                contentPadding: EdgeInsets.zero,
                title: const Text(
                  'Enable Notification Mirror',
                  style: TextStyle(fontSize: 14, fontWeight: FontWeight.w500),
                ),
                value: _mocks.mirrorNotificationsEnabled,
                onChanged: (enabled) {
                  _mocks.setMirrorNotificationsEnabled(enabled);
                  if (!enabled) {
                    setState(() {
                    _clearMirrorPreview(onlyNotification: true);
                    _notifCardPreviews.clear();
                  });
                  }
                },
              ),
              const SizedBox(height: 4),
              Row(
                children: [
                  Icon(
                    _notificationMirror.accessEnabled
                        ? Icons.verified_user_outlined
                        : Icons.lock_open_outlined,
                    size: 18,
                    color: _notificationMirror.accessEnabled
                        ? StudioColors.terracotta
                        : StudioColors.mutedInk,
                  ),
                  const SizedBox(width: 8),
                  Expanded(
                    child: Text(
                      _notificationMirror.accessEnabled
                          ? 'Notification access granted (${captured.length} captured)'
                          : 'Notification access required to capture live alerts',
                      style: const TextStyle(fontSize: 12),
                    ),
                  ),
                  if (_notificationMirror.accessEnabled &&
            _mocks.mirrorNotificationsEnabled) ...[
                    IconButton(
                      tooltip: 'Refresh notifications',
                      icon: const Icon(Icons.refresh, size: 18),
                      onPressed: () => unawaited(_notificationMirror.refresh()),
                    ),
                    if (captured.isNotEmpty)
                      IconButton(
                        tooltip: 'Clear captured notifications',
                        icon: const Icon(Icons.clear_all, size: 18),
                        onPressed: () {
                          setState(
                            () => _clearMirrorPreview(onlyNotification: true),
                          );
                          unawaited(_notificationMirror.clear());
                        },
                      ),
                  ] else
                    OutlinedButton(
                      onPressed: () =>
                          unawaited(_notificationMirror.openAccessSettings()),
                      child: const Text('Grant Access'),
                    ),
                ],
              ),
              const SizedBox(height: 8),
              const Text(
                'Privacy Filter',
                style: TextStyle(
                  fontSize: 12,
                  fontWeight: FontWeight.w600,
                  color: StudioColors.mutedInk,
                ),
              ),
              const SizedBox(height: 6),
              StudioSegmentedPill<MirrorPrivacyFilter>(
                options: const [
                  (value: MirrorPrivacyFilter.full, label: 'Show full alert'),
                  (value: MirrorPrivacyFilter.sender, label: 'Sender only'),
                  (value: MirrorPrivacyFilter.icon, label: 'App icon only'),
                ],
                selected: _mocks.privacyFilter,
                onChanged: (filter) {
                  _mocks.setPrivacyFilter(filter);
                  // Finding #2: invalidate notification draft preview whenever
                  // privacy policy changes so stale full-content images cannot persist.
                  setState(() {
                    _clearMirrorPreview(onlyNotification: true);
                    _notifCardPreviews.clear();
                  });
                },
              ),
            ],
          ),
        ),
        if (_notificationMirror.accessEnabled &&
            _mocks.mirrorNotificationsEnabled) ...[
          const SizedBox(height: 12),
          StudioCardSection(
            title: 'Live Captured Notifications',
            subtitle: 'Live e-paper previews · toggle to auto-send updates',
            child: captured.isEmpty
                ? const Padding(
                    padding: EdgeInsets.symmetric(vertical: 8),
                    child: Text(
                      'No notifications captured yet. Post a notification and tap refresh.',
                      style: TextStyle(
                        fontSize: 12,
                        color: StudioColors.mutedInk,
                      ),
                    ),
                  )
                : Column(
                    children: [
                      for (final item in captured) ...[
                        Builder(
                          builder: (context) {
                            _ensureNotifCardPreview(item);
                            final cacheKey = _notifPreviewCacheKey(item);
                            final previewPng = _notifCardPreviews[cacheKey];
                            final dims = _activeMirrorDimensions();
                            final aspect = (dims.width /
                                    dims.height.clamp(1, 10000))
                                .clamp(0.6, 2.6);
                            final rule = _mirrorRules.ruleForNotification(
                              item.packageName,
                            );
                            final autoOn = rule?.enabled ?? false;
                            return Container(
                              padding: const EdgeInsets.all(10),
                              decoration: BoxDecoration(
                                color: StudioColors.canvas,
                                borderRadius: BorderRadius.circular(12),
                                border: Border.all(
                                  color: autoOn
                                      ? StudioColors.terracotta.withValues(
                                          alpha: 0.65,
                                        )
                                      : StudioColors.hairline,
                                  width: autoOn ? 1.5 : 1,
                                ),
                              ),
                              child: Column(
                                crossAxisAlignment: CrossAxisAlignment.stretch,
                                children: [
                                  Row(
                                    children: [
                                      Expanded(
                                        child: Text(
                                          item.appLabel,
                                          maxLines: 1,
                                          overflow: TextOverflow.ellipsis,
                                          style: const TextStyle(
                                            fontSize: 13,
                                            fontWeight: FontWeight.w600,
                                          ),
                                        ),
                                      ),
                                      const Text(
                                        'Auto',
                                        style: TextStyle(
                                          fontSize: 11,
                                          color: StudioColors.mutedInk,
                                        ),
                                      ),
                                      Switch(
                                        value: autoOn,
                                        onChanged: (v) => unawaited(
                                          _toggleNotificationAutoRule(item, v),
                                        ),
                                      ),
                                    ],
                                  ),
                                  const SizedBox(height: 4),
                                  GestureDetector(
                                    onTap: () => unawaited(
                                      _previewCapturedNotification(item),
                                    ),
                                    child: Container(
                                      padding: const EdgeInsets.all(6),
                                      decoration: BoxDecoration(
                                        color: const Color(0xFF1F1D1B),
                                        borderRadius: BorderRadius.circular(10),
                                      ),
                                      child: AspectRatio(
                                        aspectRatio: aspect,
                                        child: ClipRRect(
                                          borderRadius: BorderRadius.circular(
                                            4,
                                          ),
                                          child: Container(
                                            color: Colors.white,
                                            child: previewPng != null
                                                ? Image.memory(
                                                    previewPng,
                                                    fit: BoxFit.contain,
                                                    gaplessPlayback: true,
                                                  )
                                                : const Center(
                                                    child: Icon(
                                                      Icons
                                                          .notifications_outlined,
                                                      size: 22,
                                                      color: StudioColors
                                                          .mutedInk,
                                                    ),
                                                  ),
                                          ),
                                        ),
                                      ),
                                    ),
                                  ),
                                  const SizedBox(height: 6),
                                  Row(
                                    children: [
                                      if (rule != null && autoOn) ...[
                                        Expanded(
                                          child: Text(
                                            '${rule.targetDeviceKeys.length} tag(s) · ${formatRuleStatusLine(rule)}',
                                            maxLines: 2,
                                            overflow: TextOverflow.ellipsis,
                                            style: const TextStyle(
                                              fontSize: 11,
                                              color: StudioColors.mutedInk,
                                            ),
                                          ),
                                        ),
                                        const SizedBox(width: 6),
                                        FilledButton.tonalIcon(
                                          onPressed: () => unawaited(
                                            _openMirrorRuleConfig(
                                              rule,
                                              previewPng: previewPng,
                                            ),
                                          ),
                                          icon: const Icon(
                                            Icons.tune,
                                            size: 15,
                                          ),
                                          label: const Text(
                                            'Configure',
                                            style: TextStyle(fontSize: 12),
                                          ),
                                        ),
                                      ] else
                                        TextButton.icon(
                                          onPressed: () => unawaited(
                                            _previewCapturedNotification(item),
                                          ),
                                          icon: const Icon(
                                            Icons.send_outlined,
                                            size: 15,
                                          ),
                                          label: const Text(
                                            'Send to Tag',
                                            style: TextStyle(fontSize: 12),
                                          ),
                                        ),
                                    ],
                                  ),
                                ],
                              ),
                            );
                          },
                        ),
                        if (item != captured.last) const SizedBox(height: 10),
                      ],
                    ],
                  ),
          ),
        ],
      ],
    );
  }

  Widget _buildWidgetStudioSection() {
    final widgetFixture = kMockMirrorFixtures.firstWhere(
      (f) => f.id == 'calendar-widget',
    );
    final boundWidgets = _widgetMirror.boundWidgets;
    final dims = _activeMirrorDimensions();
    return Column(
      children: [
        StudioCardSection(
          title: 'Android Widget Mirroring',
          subtitle: 'Cast home-screen widgets to your e-paper tags',
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              SwitchListTile(
                contentPadding: EdgeInsets.zero,
                title: const Text(
                  'Enable Widget Mirroring',
                  style: TextStyle(fontSize: 14, fontWeight: FontWeight.w600),
                ),
                value: _mocks.widgetMirrorEnabled,
                onChanged: _mocks.setWidgetMirrorEnabled,
              ),
              const SizedBox(height: 4),
              Wrap(
                spacing: 8,
                runSpacing: 8,
                crossAxisAlignment: WrapCrossAlignment.center,
                children: [
                  FilledButton.icon(
                    onPressed: () => unawaited(_pickAndBindAndroidWidget()),
                    icon: const Icon(Icons.add_box_outlined, size: 18),
                    label: const Text('Add Widget...'),
                  ),
                  Text(
                    'Target snapshot: ${dims.width}×${dims.height} px',
                    style: const TextStyle(
                      fontSize: 12,
                      color: StudioColors.mutedInk,
                    ),
                  ),
                ],
              ),
              if (boundWidgets.isNotEmpty) ...[
                const Divider(height: 16),
                for (final bound in boundWidgets) ...[
                  Builder(
                    builder: (context) {
                      final rule = _mirrorRules.ruleForWidget(
                        bound.appWidgetId,
                      );
                      final autoOn = rule?.enabled ?? false;
                      return Column(
                        crossAxisAlignment: CrossAxisAlignment.start,
                        children: [
                          ListTile(
                            contentPadding: EdgeInsets.zero,
                            leading: const Icon(
                              Icons.widgets_outlined,
                              color: StudioColors.terracotta,
                            ),
                            title: Text(
                              bound.label,
                              style: const TextStyle(
                                fontSize: 14,
                                fontWeight: FontWeight.w600,
                              ),
                            ),
                            subtitle: Text(
                              bound.packageName,
                              style: const TextStyle(fontSize: 12),
                              maxLines: 1,
                              overflow: TextOverflow.ellipsis,
                            ),
                            trailing: Wrap(
                              spacing: 4,
                              children: [
                                FilledButton.tonal(
                                  onPressed:
                                      (!_mocks.widgetMirrorEnabled ||
                                          _widgetMirror.isCapturing)
                                      ? null
                                      : () => unawaited(
                                          _snapshotAndroidWidget(bound),
                                        ),
                                  child: const Text('Snapshot'),
                                ),
                                IconButton(
                                  tooltip: 'Remove widget',
                                  icon: const Icon(
                                    Icons.delete_outline,
                                    size: 18,
                                  ),
                                  onPressed: () {
                                    unawaited(
                                      _mirrorRules.remove(
                                        MirrorRule.widgetId(bound.appWidgetId),
                                      ),
                                    );
                                    unawaited(
                                      _widgetMirror.removeWidget(
                                        bound.appWidgetId,
                                      ),
                                    );
                                  },
                                ),
                              ],
                            ),
                          ),
                          Row(
                            children: [
                              const Text(
                                'Auto-update',
                                style: TextStyle(
                                  fontSize: 12,
                                  color: StudioColors.mutedInk,
                                ),
                              ),
                              Switch(
                                value: autoOn,
                                onChanged: (v) => unawaited(
                                  _toggleWidgetAutoRule(bound, v),
                                ),
                              ),
                              if (rule != null && autoOn)
                                ActionChip(
                                  avatar: const Icon(Icons.tune, size: 14),
                                  label: Text(
                                    'Every ${_formatInterval(rule.minIntervalSeconds)}',
                                    style: const TextStyle(fontSize: 11),
                                  ),
                                  onPressed: () =>
                                      unawaited(_openMirrorRuleConfig(rule)),
                                ),
                            ],
                          ),
                        ],
                      );
                    },
                  ),
                  if (bound != boundWidgets.last) const Divider(height: 8),
                ],
              ],
              const Divider(height: 12),
              SwitchListTile(
                contentPadding: EdgeInsets.zero,
                title: Text(
                  widgetFixture.title,
                  style: const TextStyle(
                    fontSize: 14,
                    fontWeight: FontWeight.w600,
                  ),
                ),
                subtitle: Text(
                  '${widgetFixture.headline} · ${widgetFixture.detail}',
                  style: const TextStyle(fontSize: 12),
                ),
                value: _mocks.isFixtureActive(widgetFixture.id),
                onChanged: (v) => _mocks.toggleFixture(widgetFixture.id, v),
              ),
            ],
          ),
        ),
        const SizedBox(height: 12),
        StudioCardSection(
          title: 'Rendering Controls',
          subtitle: 'E-paper contrast & highlight tuning',
          child: Column(
            children: [
              StudioLabeledSlider(
                label: 'Contrast',
                valueLabel: '${(_mocks.contrast * 100).round()}%',
                value: _mocks.contrast,
                min: 0.4,
                max: 1.0,
                divisions: 12,
                onChanged: _mocks.setContrast,
              ),
              StudioLabeledSlider(
                label: 'Gamma / Midtones',
                valueLabel: _mocks.gamma.toStringAsFixed(2),
                value: _mocks.gamma,
                min: 0.8,
                max: 1.5,
                divisions: 14,
                onChanged: _mocks.setGamma,
              ),
              StudioLabeledSlider(
                label: 'Red / Color Accent Threshold',
                valueLabel: '${(_mocks.redAccentThreshold * 100).round()}%',
                value: _mocks.redAccentThreshold,
                min: 0.2,
                max: 1.0,
                divisions: 16,
                activeTrackColor: StudioColors.crimsonAccent,
                onChanged: _mocks.setRedAccentThreshold,
              ),
            ],
          ),
        ),
      ],
    );
  }

  Widget _buildWidgetStudioView() {
    return ListView(
      key: const ValueKey('widgets_view'),
      padding: const EdgeInsets.all(16),
      children: [
        _buildInlineMirrorPreviewCard(),
        _buildWidgetStudioSection(),
        const SizedBox(height: 12),
        _buildWidgetLayoutEditorCard(),
      ],
    );
  }

  Widget _buildNotificationMirrorView() {
    return ListView(
      key: const ValueKey('mirror_view'),
      padding: const EdgeInsets.all(16),
      children: [
        _buildInlineMirrorPreviewCard(),
        _buildNotificationMirrorSection(),
      ],
    );
  }

  Widget _buildWidgetsAndMirrorView() {
    return ListView(
      key: const ValueKey('widgets_and_mirror_view'),
      padding: const EdgeInsets.all(16),
      children: [
        _buildSavedMirrorRulesCard(),
        _buildInlineMirrorPreviewCard(),
        _buildNotificationMirrorSection(),
        const SizedBox(height: 12),
        _buildWidgetStudioSection(),
        const SizedBox(height: 12),
        _buildWidgetLayoutEditorCard(),
      ],
    );
  }

  Widget _buildPresetsView() {
    return ListView(
      key: const ValueKey('presets_view'),
      padding: const EdgeInsets.all(16),
      children: [
        StudioCardSection(
          title: 'Sample Photo Presets',
          subtitle: 'Offline reference subjects for dithering evaluation',
          child: Column(
            children: [
              for (final sample in kMockSamplePhotos) ...[
                ListTile(
                  contentPadding: EdgeInsets.zero,
                  leading: const Icon(
                    Icons.photo_library_outlined,
                    color: StudioColors.terracotta,
                  ),
                  title: Text(
                    sample.title,
                    style: const TextStyle(fontWeight: FontWeight.w600),
                  ),
                  subtitle: Text(
                    '${sample.subtitle} · Recommended: ${sample.recommendedAlgorithm}',
                    style: const TextStyle(fontSize: 12),
                  ),
                ),
                if (sample != kMockSamplePhotos.last) const Divider(height: 8),
              ],
            ],
          ),
        ),
      ],
    );
  }

  Widget _buildSettingsView({required bool wide}) {
    return ListView(
      key: const ValueKey('settings_view'),
      padding: const EdgeInsets.all(16),
      children: [
        StudioCardSection(
          title: 'Studio Preferences',
          child: Column(
            children: [
              const ListTile(
                contentPadding: EdgeInsets.zero,
                leading: Icon(Icons.palette_outlined),
                title: Text('Theme'),
                subtitle: Text('Warm Paper (Material 3 Light)'),
              ),
              const Divider(height: 8),
              SwitchListTile(
                contentPadding: EdgeInsets.zero,
                title: const Text('Android Widget Mirroring'),
                subtitle: const Text(
                  'Cast home-screen widgets to paired e-paper tags',
                ),
                value: _mocks.widgetMirrorEnabled,
                onChanged: _mocks.setWidgetMirrorEnabled,
              ),
              if (_ble.lastReport != null) ...[
                const Divider(height: 8),
                ListTile(
                  contentPadding: EdgeInsets.zero,
                  leading: const Icon(
                    Icons.copy_all_outlined,
                    color: StudioColors.terracotta,
                  ),
                  title: const Text(
                    'Copy Last Transfer Report (JSON)',
                    style: TextStyle(fontSize: 14, fontWeight: FontWeight.w500),
                  ),
                  subtitle: Text(
                    'Last upload: ${_ble.lastReport!.outcome} · ${_ble.lastReport!.e2EUs} µs',
                    style: const TextStyle(fontSize: 12),
                  ),
                  onTap: () {
                    final json = _ble.exportLastReportJson();
                    if (json != null) {
                      unawaited(Clipboard.setData(ClipboardData(text: json)));
                      _showSnack('Transfer report copied to clipboard');
                    }
                  },
                ),
              ],
            ],
          ),
        ),
        const SizedBox(height: 16),
        const Text(
          'Virtual Scripted Device (Developer)',
          style: TextStyle(
            fontSize: 13,
            fontWeight: FontWeight.w600,
            color: StudioColors.mutedInk,
          ),
        ),
        const SizedBox(height: 8),
        if (wide)
          Row(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Expanded(flex: 3, child: _buildDeviceListCard()),
              const SizedBox(width: 16),
              Expanded(flex: 4, child: _buildPreviewCard()),
              const SizedBox(width: 16),
              Expanded(flex: 3, child: _buildTransferCard()),
            ],
          )
        else ...[
          _buildDeviceListCard(),
          const SizedBox(height: 12),
          _buildPreviewCard(),
          const SizedBox(height: 12),
          _buildTransferCard(),
        ],
      ],
    );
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

    final deviceKey = tag.deviceKey;
    final capturedImage = _decodedBlePreview?.clone();
    final capturedPreview = _intake.preview;
    final capturedAlgorithm = _intake.algorithm;
    final target = _resolvedBleTarget();
    final cfg = _ble.selectedTagConfig;
    final driveModeOverride = refreshModeOverride == 'full'
        ? (fitModeOverride != null ? 0 : _selectedDriveMode)
        : (cfg?.driveModes
                  .where((m) => m.supported && m.name == refreshModeOverride)
                  .firstOrNull
                  ?.modeIndex ??
              _selectedDriveMode);

    try {
      final report = await _ble.sendTestPattern(
        refreshMode: refreshModeOverride,
        algorithm: capturedAlgorithm,
        colorSchemeWire: _colorModeWire,
        driveMode: driveModeOverride,
        encodedImage: photo,
        rotationDeg: _intake.rotationDeg,
        fitMode: fitModeOverride ?? _intake.fitMode,
        contrast: contrastOverride ?? _intake.contrast,
        autoContrast: _intake.autoContrast,
        trigger: trigger,
      );
      final completed = report != null && report.outcome == 'completed';
      if (mounted && completed && capturedImage != null) {
        final prev = _lastSentPreviews.remove(deviceKey);
        prev?.image.dispose();
        _lastSentPreviews[deviceKey] = _LastSentPreview(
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
          algorithm: capturedAlgorithm,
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

  Widget _buildDeviceListCard() {
    final devices = _controller.devices;
    final selected = _controller.selectedDevice;
    return Card(
      child: Padding(
        padding: const EdgeInsets.all(14),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            const Text(
              'Tags',
              style: TextStyle(fontWeight: FontWeight.w600, fontSize: 15),
            ),
            const SizedBox(height: 10),
            if (!_controller.isInitialized)
              const Padding(
                padding: EdgeInsets.symmetric(vertical: 12),
                child: Text(
                  'Discovering Rust targets...',
                  style: TextStyle(color: StudioColors.mutedInk),
                ),
              )
            else if (devices.isEmpty)
              const Text(
                'No tags discovered',
                style: TextStyle(color: StudioColors.mutedInk),
              )
            else
              for (final d in devices)
                Padding(
                  padding: const EdgeInsets.only(bottom: 8),
                  child: InkWell(
                    borderRadius: BorderRadius.circular(10),
                    onTap: () => unawaited(_controller.selectDevice(d)),
                    child: Container(
                      width: double.infinity,
                      padding: const EdgeInsets.all(10),
                      decoration: BoxDecoration(
                        color: selected?.id == d.id
                            ? StudioColors.terracottaSoft
                            : StudioColors.canvas,
                        borderRadius: BorderRadius.circular(10),
                        border: Border.all(
                          color: selected?.id == d.id
                              ? StudioColors.terracotta
                              : StudioColors.hairline,
                        ),
                      ),
                      child: Column(
                        crossAxisAlignment: CrossAxisAlignment.start,
                        children: [
                          Text(
                            d.label,
                            style: const TextStyle(fontWeight: FontWeight.w600),
                          ),
                          const SizedBox(height: 6),
                          Wrap(
                            spacing: 6,
                            runSpacing: 4,
                            children: [
                              if (d.supportsPipe) _capBadge('pipe'),
                              if (d.supportsCompression) _capBadge('zlib'),
                              if (d.supportsPartial) _capBadge('partial'),
                              if (d.supportsFastRefresh) _capBadge('fast'),
                            ],
                          ),
                        ],
                      ),
                    ),
                  ),
                ),
          ],
        ),
      ),
    );
  }

  Widget _capBadge(String label) {
    return Container(
      padding: const EdgeInsets.symmetric(horizontal: 6, vertical: 2),
      decoration: BoxDecoration(
        color: StudioColors.surfaceCard,
        borderRadius: BorderRadius.circular(6),
        border: Border.all(color: StudioColors.hairline),
      ),
      child: Text(
        label,
        style: const TextStyle(fontSize: 11, color: StudioColors.mutedInk),
      ),
    );
  }

  Widget _buildPreviewCard() {
    final preview = _controller.latestPreview;
    return Card(
      child: Padding(
        padding: const EdgeInsets.all(16),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Row(
              mainAxisAlignment: MainAxisAlignment.spaceBetween,
              children: [
                const Text(
                  'E-Paper Preview',
                  style: TextStyle(fontWeight: FontWeight.w600, fontSize: 15),
                ),
                Text(
                  'gen ${_controller.previewGeneration}',
                  style: const TextStyle(
                    fontSize: 12,
                    color: StudioColors.mutedInk,
                  ),
                ),
              ],
            ),
            const SizedBox(height: 12),
            PhysicalEpaperPreview(
              image: _decodedPreview,
              panelWidth:
                  preview?.width ?? (_controller.selectedDevice?.width ?? 400),
              panelHeight:
                  preview?.height ?? (_controller.selectedDevice?.height ?? 300),
              colorSchemeWire: preview?.colorSchemeWire ??
                  (_controller.selectedDevice?.colorSchemeWire ?? 0),
              algorithmLabel: _controller.algorithm,
              paletteLabel: preview?.paletteId,
              waveform: EpaperRefreshWaveform.forScheme(
                preview?.colorSchemeWire ??
                    (_controller.selectedDevice?.colorSchemeWire ?? 0),
                'full',
              ),
              isRefreshing: _controller.lastProgress?.stage == 'refreshing',
              maxHeight: 220,
              emptyText: _controller.previewBusy
                  ? 'Dithering in Rust...'
                  : 'No preview',
              errorText: _controller.previewError,
            ),
            const SizedBox(height: 12),
            if (preview != null)
              Text(
                'palette: ${preview.paletteId}  •  sha256: ${preview.fingerprintHex.substring(0, 12)}',
                style: const TextStyle(
                  fontSize: 12,
                  color: StudioColors.mutedInk,
                ),
              ),
            const SizedBox(height: 10),
            Wrap(
              spacing: 8,
              runSpacing: 8,
              children: [
                for (final alg in const [
                  'burkes',
                  'ordered',
                  'floyd_steinberg',
                  'dizzy',
                ])
                  ChoiceChip(
                    label: Text(alg),
                    selected: _controller.algorithm == alg,
                    onSelected: (_) =>
                        unawaited(_controller.setAlgorithm(alg)),
                  ),
              ],
            ),
            const SizedBox(height: 8),
            Row(
              children: [
                const Text('Contrast', style: TextStyle(fontSize: 12)),
                Expanded(
                  child: Slider(
                    value: _controller.contrast.clamp(0.8, 1.6),
                    min: 0.8,
                    max: 1.6,
                    divisions: 8,
                    activeColor: StudioColors.terracotta,
                    onChanged: (v) => unawaited(_controller.setContrast(v)),
                  ),
                ),
                Text(
                  _controller.contrast.toStringAsFixed(2),
                  style: const TextStyle(fontSize: 12),
                ),
              ],
            ),
          ],
        ),
      ),
    );
  }

  Widget _buildTransferCard() {
    final state = _controller.jobState;
    final progress = _controller.lastProgress;
    final summary = _controller.lastSummary;
    final isRunning = state == UploadJobState.running;

    return Card(
      child: Padding(
        padding: const EdgeInsets.all(14),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            const Text(
              'Transfer & Timing',
              style: TextStyle(fontWeight: FontWeight.w600, fontSize: 15),
            ),
            const SizedBox(height: 10),
            Text(
              'State: ${state.name}',
              style: TextStyle(
                fontWeight: FontWeight.w600,
                color: state == UploadJobState.completed
                    ? StudioColors.sageSuccess
                    : StudioColors.charcoal,
              ),
            ),
            if (progress != null) ...[
              const SizedBox(height: 6),
              Text(
                '${progress.stage}: ${progress.bytesSent}/${progress.totalBytes} B (${progress.elapsedMs} ms)',
                style: const TextStyle(
                  fontSize: 12,
                  color: StudioColors.mutedInk,
                ),
              ),
            ],
            if (_controller.uploadError != null) ...[
              const SizedBox(height: 6),
              Text(
                _controller.uploadError!,
                style: const TextStyle(fontSize: 12, color: Colors.redAccent),
              ),
            ],
            const SizedBox(height: 14),
            Row(
              children: [
                Expanded(
                  child: FilledButton(
                    onPressed: _controller.selectedDevice == null || isRunning
                        ? null
                        : () => unawaited(_controller.sendOnce()),
                    child: const Text('Send'),
                  ),
                ),
                const SizedBox(width: 8),
                OutlinedButton(
                  onPressed: isRunning
                      ? () => unawaited(_controller.cancel())
                      : null,
                  child: const Text('Cancel'),
                ),
              ],
            ),
            const SizedBox(height: 8),
            SizedBox(
              width: double.infinity,
              child: OutlinedButton(
                onPressed: _controller.selectedDevice == null || isRunning
                    ? null
                    : () => unawaited(_controller.sendOnce()),
                child: const Text('Resend'),
              ),
            ),
            if (summary != null) ...[
              const Divider(height: 24),
              Text(
                'Rust Report (job ${summary.jobId})',
                style: const TextStyle(
                  fontWeight: FontWeight.w600,
                  fontSize: 13,
                ),
              ),
              const SizedBox(height: 6),
              Text(
                'outcome: ${summary.outcome}\n'
                'writes: ${summary.writes}  retx: ${summary.retransmissions}\n'
                'raw: ${summary.rawBytes} B  encoded: ${summary.encodedBytes} B\n'
                'e2e: ${summary.e2EUs} µs',
                style: const TextStyle(
                  fontSize: 12,
                  color: StudioColors.mutedInk,
                ),
              ),
            ],
          ],
        ),
      ),
    );
  }
}
