// ignore_for_file: deprecated_member_use
import 'dart:async';
import 'dart:io';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_rust_bridge/flutter_rust_bridge_for_generated.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:opendisplay_studio/main.dart';
import 'package:opendisplay_studio/src/android/android_mirror_feature.dart';
import 'package:opendisplay_studio/src/android/mirror_rules.dart';
import 'package:opendisplay_studio/src/android/notification_mirror_bridge.dart';
import 'package:opendisplay_studio/src/android/quick_send_bridge.dart';
import 'package:opendisplay_studio/src/android/widget_layout_composer.dart';
import 'package:opendisplay_studio/src/android/widget_mirror_bridge.dart';
import 'support/rust_mirror_store_test_helper.dart';
import 'package:opendisplay_studio/src/ble/universal_ble_adapter.dart';
import 'package:opendisplay_studio/src/bridge/studio_bridge.dart';
import 'package:opendisplay_studio/src/rust/frb_generated.dart' show RustLib;
import 'package:opendisplay_studio/src/intake/image_intake.dart';
import 'package:opendisplay_studio/src/mock/studio_mocks.dart';
import 'package:opendisplay_studio/src/platform/studio_platform_config.dart';
import 'package:opendisplay_studio/src/rust/api.dart' as frb;
import 'package:opendisplay_studio/src/rust/ble.dart' as frb_ble;
import 'package:opendisplay_studio/src/rust/lab.dart' as frb_lab;
import 'package:opendisplay_studio/src/shell/studio_shell.dart';

// ---------------------------------------------------------------------------
// Shared lightweight test doubles
// ---------------------------------------------------------------------------

class _OfflineBridge implements StudioBridge {
  @override
  Future<void> ensureInitialized() async {}

  @override
  List<frb.BridgeDeviceInfo> listScriptedDevices() => const [];

  @override
  BigInt allocateJobId() => BigInt.one;

  @override
  bool cancelUpload(BigInt jobId) => true;

  @override
  Future<frb.PreviewResponse> renderPreviewRgba(frb.PreviewRequest req) async =>
      frb.PreviewResponse(
        generation: req.generation,
        width: req.width,
        height: req.height,
        colorSchemeWire: req.colorSchemeWire,
        paletteId: 'ideal_mono',
        previewRgba: Uint8List(req.width * req.height * 4),
        canonicalPixels: Uint8List(req.width * req.height),
        fingerprintHex: '0' * 64,
      );

  @override
  Stream<frb.UploadProgressEvent> runScriptedUpload(
    frb.ScriptedUploadRequest req,
  ) => const Stream.empty();

  @override
  Future<frb.UploadSummary> runScriptedUploadOnce(
    frb.ScriptedUploadRequest req,
  ) async => frb.UploadSummary(
    jobId: req.jobId,
    deviceId: req.deviceId,
    outcome: 'completed',
    writes: BigInt.zero,
    retransmissions: BigInt.zero,
    rawBytes: BigInt.zero,
    encodedBytes: BigInt.zero,
    transferUs: BigInt.zero,
    refreshUs: BigInt.zero,
    e2EUs: BigInt.zero,
  );
}

class _StubBleDriver implements BlePlatformDriver {
  final _availCtrl = StreamController<BleAdapterStatus>.broadcast();
  final _scanCtrl = StreamController<BlePlatformAdv>.broadcast();

  @override
  Stream<BleAdapterStatus> get availabilityStream => _availCtrl.stream;

  @override
  Stream<BlePlatformAdv> get scanStream => _scanCtrl.stream;

  @override
  Stream<bool> connectionStream(String deviceKey) => const Stream.empty();

  @override
  Stream<Uint8List> notificationStream(String deviceKey, String charUuid) =>
      const Stream.empty();

  @override
  Future<BleAdapterStatus> ensureReady({bool requestPermissions = true}) async =>
      BleAdapterStatus.ready;

  @override
  Future<void> startScan() async {}

  @override
  Future<void> stopScan() async {}

  @override
  Future<void> connect(String deviceKey) async {}

  @override
  Future<void> disconnect(String deviceKey) async {}

  @override
  Future<BleDiscoveredCharInfo> discoverOpenDisplayChar(
    String deviceKey,
  ) async => const BleDiscoveredCharInfo(
    serviceUuid: '00002446-0000-1000-8000-00805f9b34fb',
    characteristicUuid: '00002446-0000-1000-8000-00805f9b34fb',
    write: true,
    writeWithoutResponse: true,
    notify: true,
  );

  @override
  Future<int?> requestMtu(String deviceKey, int mtu) async => 247;

  @override
  Future<void> requestConnectionPriority(
    String deviceKey,
    BleConnectionPriorityHint priority,
  ) async {}

  @override
  Future<void> subscribeNotifications(
    String deviceKey,
    String serviceUuid,
    String charUuid,
  ) async {}

  @override
  Future<void> unsubscribe(
    String deviceKey,
    String serviceUuid,
    String charUuid,
  ) async {}

  @override
  Future<void> write(
    String deviceKey,
    String serviceUuid,
    String charUuid,
    Uint8List data, {
    required bool withResponse,
  }) async {}

  Future<void> dispose() async {
    await _availCtrl.close();
    await _scanCtrl.close();
  }
}

class _ControllableBleController extends BleBridgeController {
  _ControllableBleController({
    required super.driver,
    List<frb_ble.DiscoveredDisplay> initialTags = const [],
  }) : _tags = List.of(initialTags),
       _selected = initialTags.isEmpty ? null : initialTags.first,
       super(simulated: true);

  final List<frb_ble.DiscoveredDisplay> _tags;
  frb_ble.DiscoveredDisplay? _selected;
  final Map<String, Completer<String>> delayedUploads = {};
  final List<({String deviceKey, String trigger, String algorithm, String fitMode, bool autoContrast})>
  sentRequests = [];

  bool get hasActiveListeners => hasListeners;

  void setSelected(frb_ble.DiscoveredDisplay? tag) {
    _selected = tag;
    notifyListeners();
  }

  @override
  bool get isUploading => delayedUploads.isNotEmpty;

  @override
  bool isUploadingDevice(String deviceKey) =>
      delayedUploads.containsKey(deviceKey);

  @override
  BleAdapterStatus get status => BleAdapterStatus.ready;

  @override
  frb_ble.DiscoveredDisplay? get selectedTag => _selected;

  @override
  List<frb_ble.DiscoveredDisplay> get visibleTags => List.unmodifiable(_tags);

  @override
  void selectTag(frb_ble.DiscoveredDisplay tag, {bool autoProbe = true}) {
    _selected = tag;
    notifyListeners();
  }

  @override
  Future<void> loadRememberedDevices() async {}

  @override
  Future<void> discoverAndPrefetchConfigs({
    Duration scanDuration = const Duration(seconds: 15),
    bool requestPermissions = false,
  }) async {}

  @override
  Future<void> cancelUpload({String? deviceKey}) async {
    final key = deviceKey ?? _selected?.deviceKey;
    if (key != null) {
      final c = delayedUploads.remove(key);
      if (c != null && !c.isCompleted) {
        c.complete('cancelled');
      }
      notifyListeners();
    }
  }

  @override
  Future<frb_ble.TransferSessionReport?> sendTestPattern({
    String? deviceKeyOverride,
    String refreshMode = 'full',
    String algorithm = 'burkes',
    int colorSchemeWire = 0xFF,
    int? driveMode,
    Uint8List? encodedImage,
    int rotationDeg = 0,
    String fitMode = 'cover',
    double contrast = 1.0,
    double exposure = 1.0,
    double saturation = 1.0,
    double toneMapKnee = 0.0,
    bool autoContrast = false,
    String trigger = 'foreground',
    String? labMethod,
    frb_lab.DitherLabParams? labParams,
  }) async {
    final key = deviceKeyOverride ?? _selected?.deviceKey ?? 'unknown';
    sentRequests.add((
      deviceKey: key,
      trigger: trigger,
      algorithm: algorithm,
      fitMode: fitMode,
      autoContrast: autoContrast,
    ));
    String outcome = 'completed';
    final pending = delayedUploads[key];
    if (pending != null) {
      outcome = await pending.future;
      delayedUploads.remove(key);
    }
    return frb_ble.TransferSessionReport(
      jobId: BigInt.from(sentRequests.length),
      connectionId: BigInt.one,
      deviceKey: key,
      simulated: true,
      maxWriteValue: 244,
      maxWriteNrValue: 244,
      configReadOk: true,
      panelWidth: 800,
      panelHeight: 480,
      colorSchemeWire: 0,
      compressedUpload: false,
      outcome: outcome,
      writes: BigInt.one,
      retransmissions: BigInt.zero,
      rawBytes: BigInt.from(encodedImage?.length ?? 0),
      encodedBytes: BigInt.from(encodedImage?.length ?? 0),
      transferUs: BigInt.from(100),
      refreshUs: BigInt.from(100),
      e2EUs: BigInt.from(200),
    );
  }
}

class _TrackedIntakeController extends ImageIntakeController {
  _TrackedIntakeController({required super.driver});

  bool get hasActiveListeners => hasListeners;
}

class _TrackedMockStore extends StudioMockStore {
  bool get hasActiveListeners => hasListeners;
}

class _DelayedPickIntakeDriver implements ImageIntakeDriver {
  int pickCalls = 0;
  Completer<ImageIntakeBatch?>? nextPickGate;

  @override
  Stream<ImageIntakeBatch> get incomingShareStream => const Stream.empty();

  @override
  Future<void> clearTransientIntakeCache() async {}

  @override
  Future<ImageIntakeBatch?> getInitialSharedBatch() async => null;

  @override
  Future<ImageIntakeBatch?> pickVisualMedia({
    required bool allowMultiple,
    int maxItems = 10,
    ImageRetentionMode retention = ImageRetentionMode.transient,
  }) async {
    pickCalls += 1;
    final gate = nextPickGate;
    if (gate != null) {
      nextPickGate = null;
      return gate.future;
    }
    return null;
  }

  @override
  Future<Uint8List> readItemBytes(IntakeItem item) async =>
      item.inlineBytes ?? Uint8List.fromList([0x89, 0x50, 0x4E, 0x47, 1, 2]);
}

class _RecordingQuickSendDriver implements QuickSendDriver {
  bool pending = false;
  int consumeCalls = 0;
  final _ctrl = StreamController<void>.broadcast();
  final List<({String? targetName, String state})> tileUpdates = [];

  void trigger() => _ctrl.add(null);

  @override
  Future<bool> consumePendingQuickSend() async {
    consumeCalls += 1;
    final p = pending;
    pending = false;
    return p;
  }

  @override
  Stream<void> get quickSendEvents => _ctrl.stream;

  @override
  Future<void> updateTileState({
    required String? targetName,
    required String state,
  }) async {
    tileUpdates.add((targetName: targetName, state: state));
  }

  Future<void> dispose() => _ctrl.close();
}

class _DelayedNotificationDriver implements NotificationMirrorDriver {
  _DelayedNotificationDriver({
    this.enabled = false,
    List<CapturedNotification> initial = const [],
  }) : items = List.of(initial);

  bool enabled;
  List<CapturedNotification> items;
  bool openedSettings = false;
  Completer<NotificationAssets?>? assetsGate;
  final _events = StreamController<List<CapturedNotification>>.broadcast();

  @override
  Future<bool> isAccessEnabled() async => enabled;

  @override
  Future<void> openAccessSettings() async {
    openedSettings = true;
  }

  @override
  Future<List<CapturedNotification>> getCapturedNotifications() async =>
      List.of(items);

  @override
  Future<NotificationAssets?> getNotificationAssets(String key) async {
    if (assetsGate != null) {
      return assetsGate!.future;
    }
    return null;
  }

  @override
  Future<void> clearNotifications() async {
    items = [];
    _events.add(const []);
  }

  @override
  Stream<List<CapturedNotification>> get notificationEvents => _events.stream;

  void dispose() => _events.close();
}

class _DelayedWidgetDriver implements WidgetMirrorDriver {
  final List<BoundAndroidWidget> bound = [];
  Completer<Uint8List?>? snapshotGate;

  @override
  Future<List<InstalledWidgetProvider>> listInstalledWidgets() async =>
      const [];

  @override
  Future<List<BoundAndroidWidget>> getBoundWidgets() async => List.of(bound);

  @override
  Future<BoundAndroidWidget?> pickAndBindWidget({String? provider}) async =>
      null;

  @override
  Future<Uint8List?> captureWidgetSnapshot({
    required int appWidgetId,
    required int width,
    required int height,
    double scaleFactor = 1.0,
    double targetDensity = 0.0,
  }) async {
    if (snapshotGate != null) {
      return snapshotGate!.future;
    }
    return null;
  }

  @override
  Future<void> removeWidget(int appWidgetId) async {
    bound.removeWhere((w) => w.appWidgetId == appWidgetId);
  }
}

class _MemoryRulePersistence extends RustTestMirrorRulePersistence {}

// ---------------------------------------------------------------------------
// Portable gallery / fake playlist producer (OD-143 / OD-147 fixture)
// ---------------------------------------------------------------------------

class _PlaylistSettings {
  const _PlaylistSettings({
    this.fitMode,
    this.autoContrast,
    this.algorithm,
  });

  final String? fitMode;
  final bool? autoContrast;
  final String? algorithm;

  _PlaylistSettings resolveOver(_PlaylistSettings base) => _PlaylistSettings(
    fitMode: fitMode ?? base.fitMode,
    autoContrast: autoContrast ?? base.autoContrast,
    algorithm: algorithm ?? base.algorithm,
  );
}

class _PlaylistEntry {
  const _PlaylistEntry({
    required this.id,
    required this.bytes,
    this.override = const _PlaylistSettings(),
  });

  final String id;
  final Uint8List bytes;
  final _PlaylistSettings override;
}

class _FakePlaylistProducer {
  _FakePlaylistProducer({
    required this.entries,
    required this.groupPreset,
    required this.targetKeys,
  });

  final List<_PlaylistEntry> entries;
  _PlaylistSettings groupPreset;
  final List<String> targetKeys;
  int _cursor = 0;

  _PlaylistEntry get currentEntry => entries[_cursor % entries.length];

  _PlaylistSettings resolvedFor(_PlaylistEntry entry) =>
      entry.override.resolveOver(groupPreset);

  Future<Map<String, String>> advanceAndDispatch(
    _ControllableBleController ble,
  ) async {
    _cursor = (_cursor + 1) % entries.length;
    final entry = currentEntry;
    final resolved = resolvedFor(entry);
    final outcomes = <String, String>{};
    await Future.wait([
      for (final targetKey in targetKeys)
        ble
            .sendTestPattern(
              deviceKeyOverride: targetKey,
              encodedImage: entry.bytes,
              algorithm: resolved.algorithm ?? 'burkes',
              fitMode: resolved.fitMode ?? 'cover',
              autoContrast: resolved.autoContrast ?? false,
              trigger: 'playlist',
            )
            .then((report) {
              outcomes[targetKey] = report?.outcome ?? 'failed';
            }),
    ]);
    return outcomes;
  }
}

// ---------------------------------------------------------------------------
// Delayed emulator / fake rendezvous peer fixture (OD-143)
// ---------------------------------------------------------------------------

class _RemoteDeliveryRequest {
  _RemoteDeliveryRequest({
    required this.requestId,
    required this.targetId,
    required this.sourceBytes,
    required this.renderedProfileRevision,
    required this.isProxyForPhysicalPanel,
  });

  final String requestId;
  final String targetId;
  final Uint8List sourceBytes;
  int renderedProfileRevision;
  final bool isProxyForPhysicalPanel;

  bool cancelled = false;
  bool emulatorCommitted = false;
  bool physicalConfirmed = false;
  int rerenderCount = 0;
  int transferCount = 0;
  int panelRefreshCounter = 0;
}

class _FakeRendezvousCoordinator {
  _FakeRendezvousCoordinator({required this.ownerId});

  final BigInt ownerId;
  int _nextAttemptId = 1;
  int totalDeviceLeasesDuringWait = 0;
  final Map<String, _RemoteDeliveryRequest> _requests = {};
  final Set<String> _inFlightTransfers = {};

  _RemoteDeliveryRequest submitDeferred({
    required String requestId,
    required String targetId,
    required Uint8List sourceBytes,
    required int initialProfileRevision,
    required bool isProxyForPhysicalPanel,
  }) {
    final req = _RemoteDeliveryRequest(
      requestId: requestId,
      targetId: targetId,
      sourceBytes: sourceBytes,
      renderedProfileRevision: initialProfileRevision,
      isProxyForPhysicalPanel: isProxyForPhysicalPanel,
    );
    _requests[requestId] = req;
    // Deferred offline submission acquires zero leases in the production Rust table.
    totalDeviceLeasesDuringWait += frb.transportActiveLeaseCount();
    return req;
  }

  /// Handles an incoming emulator connection offer through the production Rust
  /// target-lease admission table (`S2`). Deduplicates duplicate offers, rejects
  /// stale renders and rerenders from retained source, and separates emulator
  /// commit from downstream physical confirmation.
  Future<bool> onEmulatorOffer({
    required String requestId,
    required int liveProfileRevision,
    required String claimingBindingId,
    required String activeBindingId,
  }) async {
    final req = _requests[requestId];
    if (req == null || req.cancelled || req.emulatorCommitted) return false;
    if (claimingBindingId != activeBindingId) return false;
    if (!_inFlightTransfers.add(requestId)) return false;

    final attemptId = BigInt.from(_nextAttemptId++);
    final jobId = frb.allocateJobId();
    final grant = frb.transportTryAcquireTargetLease(
      canonicalTargetId: req.targetId,
      ownerId: ownerId,
      attemptId: attemptId,
      jobId: jobId,
      routeKind: 'lan',
    );
    if (!grant.acquired) {
      frb.releaseJobId(jobId: jobId);
      _inFlightTransfers.remove(requestId);
      return false;
    }
    try {
      if (req.renderedProfileRevision != liveProfileRevision) {
        // Stale render rejected; rerender from retained source.
        req.rerenderCount += 1;
        req.renderedProfileRevision = liveProfileRevision;
      }
      await Future<void>.delayed(Duration.zero);
      if (req.cancelled) return false;
      req.transferCount += 1;
      req.emulatorCommitted = true;
      if (!req.isProxyForPhysicalPanel) {
        req.panelRefreshCounter += 1;
      }
      return true;
    } finally {
      frb.transportReleaseTargetLease(
        canonicalTargetId: req.targetId,
        ownerId: ownerId,
        attemptId: attemptId,
        connectionGeneration: grant.connectionGeneration,
      );
      frb.releaseJobId(jobId: jobId);
      _inFlightTransfers.remove(requestId);
    }
  }

  void cancel(String requestId) {
    final req = _requests[requestId];
    if (req != null) {
      req.cancelled = true;
    }
  }

  bool onPhysicalConfirmation(String requestId) {
    final req = _requests[requestId];
    if (req == null || req.cancelled || !req.emulatorCommitted) return false;
    if (req.physicalConfirmed) return false;
    req.physicalConfirmed = true;
    req.panelRefreshCounter += 1;
    return true;
  }
}

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();

  test('OD-147 StudioNavigationResolver matrix across capabilities and widths', () {
    // 1. Portable (no Android features) at narrow and wide.
    final portableNarrow = StudioNavigationResolver.resolve(
      destination: StudioDestination.studio,
      capabilities: const StudioCapabilities.portable(),
      isDesktop: false,
    );
    expect(portableNarrow.visibleDestinations, [
      StudioDestination.studio,
      StudioDestination.tags,
      StudioDestination.settings,
    ]);
    expect(portableNarrow.title, 'OpenDisplay');

    final portableWide = StudioNavigationResolver.resolve(
      destination: StudioDestination.presets,
      capabilities: const StudioCapabilities.portable(),
      isDesktop: true,
    );
    expect(portableWide.visibleDestinations, [
      StudioDestination.studio,
      StudioDestination.tags,
      StudioDestination.presets,
      StudioDestination.settings,
    ]);
    expect(portableWide.effectiveDestination, StudioDestination.presets);

    // 2. Wide-only presets on narrow resolves to Studio (not Mirror!).
    final presetsOnNarrow = StudioNavigationResolver.resolve(
      destination: StudioDestination.presets,
      capabilities: const StudioCapabilities.android(),
      isDesktop: false,
    );
    expect(presetsOnNarrow.effectiveDestination, StudioDestination.studio);
    expect(presetsOnNarrow.selectedIndex, 0);
    expect(presetsOnNarrow.title, 'OpenDisplay');

    // 3. Widgets on narrow with both Android sources groups into Mirror tab.
    final widgetsOnAndroidNarrow = StudioNavigationResolver.resolve(
      destination: StudioDestination.widgets,
      capabilities: const StudioCapabilities.android(),
      isDesktop: false,
    );
    expect(widgetsOnAndroidNarrow.effectiveDestination, StudioDestination.mirror);
    expect(widgetsOnAndroidNarrow.isGroupedMirrorOnMobile, isTrue);
    expect(widgetsOnAndroidNarrow.title, 'Widgets & Mirror');

    // 4. Only notificationMirror enabled: restoring Widgets falls back to Studio.
    const notifOnly = StudioCapabilities(
      notificationMirror: true,
      widgetMirror: false,
    );
    final restoreWidgetsNotifOnly = StudioNavigationResolver.resolve(
      destination: StudioDestination.widgets,
      capabilities: notifOnly,
      isDesktop: true,
    );
    expect(restoreWidgetsNotifOnly.effectiveDestination, StudioDestination.studio);
    expect(restoreWidgetsNotifOnly.visibleDestinations, [
      StudioDestination.studio,
      StudioDestination.mirror,
      StudioDestination.tags,
      StudioDestination.presets,
      StudioDestination.settings,
    ]);

    final notifOnlyNarrow = StudioNavigationResolver.resolve(
      destination: StudioDestination.mirror,
      capabilities: notifOnly,
      isDesktop: false,
    );
    expect(notifOnlyNarrow.isGroupedMirrorOnMobile, isFalse);
    expect(notifOnlyNarrow.title, 'Notification Mirror');

    // 5. Only widgetMirror enabled: restoring Mirror falls back to Studio.
    const widgetOnly = StudioCapabilities(
      notificationMirror: false,
      widgetMirror: true,
    );
    final restoreMirrorWidgetOnly = StudioNavigationResolver.resolve(
      destination: StudioDestination.mirror,
      capabilities: widgetOnly,
      isDesktop: false,
    );
    expect(restoreMirrorWidgetOnly.effectiveDestination, StudioDestination.studio);
    expect(restoreMirrorWidgetOnly.visibleDestinations, [
      StudioDestination.studio,
      StudioDestination.tags,
      StudioDestination.widgets,
      StudioDestination.settings,
    ]);
  });

  testWidgets(
    'OD-147 production startup without Android features invokes zero Android adapters at both widths',
    (tester) async {
      tester.view.physicalSize = const Size(390, 844);
      tester.view.devicePixelRatio = 1.0;
      addTearDown(() {
        tester.view.resetPhysicalSize();
        tester.view.resetDevicePixelRatio();
      });

      var androidChannelCalls = 0;
      const mirrorChannels = [
        MethodChannel('org.opendisplay.studio/notification_mirror'),
        MethodChannel('org.opendisplay.studio/widget_mirror'),
        MethodChannel('org.opendisplay.studio/quick_send'),
        MethodChannel('org.opendisplay.studio/image_intake'),
        MethodChannel('org.opendisplay.studio/image_intake_events'),
      ];
      for (final ch in mirrorChannels) {
        TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
            .setMockMethodCallHandler(ch, (call) async {
              androidChannelCalls += 1;
              return null;
            });
      }
      addTearDown(() {
        for (final ch in mirrorChannels) {
          TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
              .setMockMethodCallHandler(ch, null);
        }
      });

      final bleDriver = _StubBleDriver();
      final tag = frb_ble.DiscoveredDisplay(
        deviceKey: 'ble:AA:BB:CC:DD:EE:01',
        scanGeneration: BigInt.one,
        localName: 'Desk Tag',
        rssi: -55,
        hasMsd: true,
      );
      final ble = _ControllableBleController(
        driver: bleDriver,
        initialTags: [tag],
      );
      final intake = ImageIntakeController(driver: _DelayedPickIntakeDriver());
      final mocks = StudioMockStore();
      var fakeNow = DateTime(2026, 12, 20, 12, 0, 0);

      final portableConfig = StudioPlatformConfig.portable(
        autoDiscoverOnBoot: false,
        clock: () => fakeNow,
        createNotificationMirrorDriver: () =>
            throw StateError('notification mirror must not be created'),
        createWidgetMirrorDriver: () =>
            throw StateError('widget mirror must not be created'),
        createQuickSendDriver: () =>
            throw StateError('quick send must not be created'),
        createMirrorRuleStore: () =>
            throw StateError('mirror rule store must not be created'),
        queryBackgroundMirrorStatus: () =>
            throw StateError('bg mirror status must not be queried'),
      );

      // Boot WITHOUT injecting intakeController so production StudioPlatformConfig.portable()
      // exercises its default NoopImageIntakeDriver (zero Android intake channel calls).
      await tester.pumpWidget(
        OpenDisplayStudioApp(
          platformConfig: portableConfig,
          bridge: _OfflineBridge(),
          bleController: ble,
          mockStore: mocks,
        ),
      );
      await tester.pumpAndSettle();
      expect(androidChannelCalls, 0);

      // Re-mount with controllable intake for subsequent in-memory test steps.
      await tester.pumpWidget(
        OpenDisplayStudioApp(
          platformConfig: portableConfig,
          bridge: _OfflineBridge(),
          bleController: ble,
          intakeController: intake,
          mockStore: mocks,
        ),
      );
      await tester.pumpAndSettle();

      // Narrow: Studio, My Tags, Settings only; zero Mirror/Widgets routes.
      expect(find.byType(NavigationBar), findsOneWidget);
      expect(find.text('Studio'), findsOneWidget);
      expect(find.text('My Tags'), findsOneWidget);
      expect(find.text('Settings'), findsOneWidget);
      expect(find.text('Widgets & Mirror'), findsNothing);
      expect(find.text('Widget Studio'), findsNothing);
      expect(find.text('Notification Mirror'), findsNothing);

      // Import in-memory bytes and advance clock + pause/resume.
      await intake.loadInMemoryImage(
        Uint8List.fromList([0x89, 0x50, 0x4E, 0x47, 1, 2, 3, 4]),
        id: 'portable-img-1',
      );
      fakeNow = fakeNow.add(const Duration(seconds: 15));
      await tester.pump(const Duration(seconds: 5));
      tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.inactive);
      await tester.pump();
      tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.hidden);
      await tester.pump();
      tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.paused);
      await tester.pump();
      tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.hidden);
      await tester.pump();
      tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.inactive);
      await tester.pump();
      tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.resumed);
      await tester.pumpAndSettle();

      // Settings must NOT show hidden Android Widget Mirroring toggle.
      await tester.tap(find.text('Settings'));
      await tester.pumpAndSettle();
      expect(find.text('Studio Preferences'), findsOneWidget);
      expect(find.text('Android Widget Mirroring'), findsNothing);

      // Wide: Photo Studio, Tag Manager, Presets & Profiles, Settings only.
      tester.view.physicalSize = const Size(1280, 800);
      await tester.pumpAndSettle();
      expect(find.byType(NavigationRail), findsOneWidget);
      expect(find.text('Photo Studio'), findsOneWidget);
      expect(find.text('Tag Manager'), findsOneWidget);
      expect(find.text('Presets & Profiles'), findsOneWidget);
      expect(find.text('Widget Studio'), findsNothing);
      expect(find.text('Notification Mirror'), findsNothing);

      expect(androidChannelCalls, 0);

      await tester.pumpWidget(const SizedBox.shrink());
      await tester.pump();
      ble.dispose();
      intake.dispose();
      mocks.dispose();
      await bleDriver.dispose();
    },
  );

  testWidgets(
    'OD-147 resize 767 -> 768 -> 767 preserves semantic destination, photo, and tag search',
    (tester) async {
      tester.view.physicalSize = const Size(1280, 800);
      tester.view.devicePixelRatio = 1.0;
      addTearDown(() {
        tester.view.resetPhysicalSize();
        tester.view.resetDevicePixelRatio();
      });

      final bleDriver = _StubBleDriver();
      final ble = _ControllableBleController(driver: bleDriver);
      final intake = ImageIntakeController(driver: _DelayedPickIntakeDriver());
      final mocks = StudioMockStore();

      await tester.pumpWidget(
        OpenDisplayStudioApp(
          capabilities: const StudioCapabilities.android(),
          bridge: _OfflineBridge(),
          bleController: ble,
          intakeController: intake,
          mockStore: mocks,
          autoDiscoverOnBoot: false,
          notificationMirrorDriver: _DelayedNotificationDriver(),
          widgetMirrorDriver: _DelayedWidgetDriver(),
          mirrorRuleStore: MirrorRuleStore(
            persistence: _MemoryRulePersistence(),
          ),
        ),
      );
      await tester.pumpAndSettle();

      // Load photo and rotate it.
      await intake.loadInMemoryImage(
        Uint8List.fromList([0x89, 0x50, 0x4E, 0x47, 9, 8, 7]),
        id: 'resize-photo',
      );
      await intake.rotateClockwise();
      expect(intake.rotationDeg, 90);

      // Select wide-only Presets & Profiles.
      await tester.tap(find.text('Presets & Profiles'));
      await tester.pumpAndSettle();
      expect(find.byKey(const ValueKey('presets_view')), findsOneWidget);
      expect(find.text('Sample Photo Presets'), findsOneWidget);

      // Narrow to 767 px: body, title, and nav bar ALL agree on Studio fallback.
      tester.view.physicalSize = const Size(767, 800);
      await tester.pumpAndSettle();
      expect(find.byType(NavigationBar), findsOneWidget);
      final navBar = tester.widget<NavigationBar>(find.byType(NavigationBar));
      expect(navBar.selectedIndex, 0);
      expect(find.text('OpenDisplay'), findsOneWidget);
      expect(find.byKey(const ValueKey('studio_view')), findsOneWidget);
      expect(find.byKey(const ValueKey('presets_view')), findsNothing);

      // Widen back to 768 px: semantic destination `presets` is restored!
      tester.view.physicalSize = const Size(768, 800);
      await tester.pumpAndSettle();
      expect(find.byType(NavigationRail), findsOneWidget);
      expect(find.byKey(const ValueKey('presets_view')), findsOneWidget);
      expect(intake.rotationDeg, 90);
      expect(intake.selectedBytes, isNotNull);

      // Tag search survives narrow <-> wide transition.
      await tester.tap(find.text('Tag Manager'));
      await tester.pumpAndSettle();
      tester.view.physicalSize = const Size(767, 800);
      await tester.pumpAndSettle();
      await tester.enterText(find.byType(TextField).first, 'Kitchen');
      await tester.pumpAndSettle();
      expect(mocks.searchQuery, 'Kitchen');

      tester.view.physicalSize = const Size(1280, 800);
      await tester.pumpAndSettle();
      expect(mocks.searchQuery, 'Kitchen');
      expect(find.text('Kitchen'), findsOneWidget);

      await tester.pumpWidget(const SizedBox.shrink());
      await tester.pump();
      ble.dispose();
      intake.dispose();
      mocks.dispose();
      await bleDriver.dispose();
    },
  );

  testWidgets(
    'OD-147 restoring Widgets with only notifications enabled falls back safely and exposes setup when denied',
    (tester) async {
      tester.view.physicalSize = const Size(390, 844);
      tester.view.devicePixelRatio = 1.0;
      addTearDown(() {
        tester.view.resetPhysicalSize();
        tester.view.resetDevicePixelRatio();
      });

      final notifDriver = _DelayedNotificationDriver(enabled: false);
      final config = StudioPlatformConfig(
        capabilities: const StudioCapabilities(
          notificationMirror: true,
          widgetMirror: false,
          quickSend: false,
        ),
        autoDiscoverOnBoot: false,
        enableForegroundMirrorScheduler: false,
        createNotificationMirrorDriver: () => notifDriver,
        createWidgetMirrorDriver: () =>
            throw StateError('widget driver must not be called'),
        createQuickSendDriver: () =>
            throw StateError('quick send driver must not be called'),
        createMirrorRuleStore: () =>
            MirrorRuleStore(persistence: _MemoryRulePersistence()),
        queryBackgroundMirrorStatus: () async => const {},
      );

      await tester.pumpWidget(
        OpenDisplayStudioApp(
          platformConfig: config,
          initialDestination: StudioDestination.widgets,
          bridge: _OfflineBridge(),
        ),
      );
      await tester.pumpAndSettle();

      // Restored Widgets falls back safely to Studio.
      expect(find.byKey(const ValueKey('studio_view')), findsOneWidget);
      expect(find.text('Widgets & Mirror'), findsNothing);
      expect(find.text('Mirror'), findsOneWidget);

      // Navigate to Mirror: permission denied still offers setup!
      await tester.tap(find.text('Mirror'));
      await tester.pumpAndSettle();
      expect(find.byKey(const ValueKey('mirror_view')), findsOneWidget);
      expect(find.text('Grant Access'), findsOneWidget);
      await tester.tap(find.text('Grant Access'));
      await tester.pump();
      expect(notifDriver.openedSettings, isTrue);

      await tester.pumpWidget(const SizedBox.shrink());
      await tester.pump();
      notifDriver.dispose();
    },
  );

  testWidgets(
    'OD-147 Quick-Send serializes cold pending + simultaneous resume/stream, supports cancel/retry, and blocks mid-pick target change',
    (tester) async {
      final bleDriver = _StubBleDriver();
      final tagA = frb_ble.DiscoveredDisplay(
        deviceKey: 'ble:AA:AA:AA:AA:AA:01',
        scanGeneration: BigInt.one,
        localName: 'Tag A',
        rssi: -50,
        hasMsd: true,
      );
      final tagB = frb_ble.DiscoveredDisplay(
        deviceKey: 'ble:BB:BB:BB:BB:BB:02',
        scanGeneration: BigInt.one,
        localName: 'Tag B',
        rssi: -52,
        hasMsd: true,
      );
      final ble = _ControllableBleController(
        driver: bleDriver,
        initialTags: [tagA, tagB],
      );
      final intakeDriver = _DelayedPickIntakeDriver();
      final pickGate1 = Completer<ImageIntakeBatch?>();
      intakeDriver.nextPickGate = pickGate1;
      final intake = ImageIntakeController(driver: intakeDriver);
      final quickSend = _RecordingQuickSendDriver()..pending = true;

      await tester.pumpWidget(
        OpenDisplayStudioApp(
          capabilities: const StudioCapabilities(
            notificationMirror: false,
            widgetMirror: false,
            quickSend: true,
          ),
          bridge: _OfflineBridge(),
          bleController: ble,
          intakeController: intake,
          autoDiscoverOnBoot: false,
          quickSendDriver: quickSend,
        ),
      );
      await tester.pump();

      // Simultaneous resume + live stream trigger while cold pending pick is open.
      tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.resumed);
      quickSend.trigger();
      await tester.pump();

      // Exactly ONE picker opened!
      expect(intakeDriver.pickCalls, 1);

      // Cancel picker -> zero sends, busy clears so retry works.
      pickGate1.complete(null);
      await tester.pumpAndSettle();
      expect(ble.sentRequests, isEmpty);

      // Retry -> completes pick and sends ONCE to Tag A.
      final pickGate2 = Completer<ImageIntakeBatch?>();
      intakeDriver.nextPickGate = pickGate2;
      quickSend.trigger();
      await tester.pump();
      expect(intakeDriver.pickCalls, 2);
      pickGate2.complete(
        ImageIntakeBatch(
          source: ImageIntakeSource.localPicker,
          retention: ImageRetentionMode.transient,
          items: [
            IntakeItem(
              id: 'qs-1',
              orderIndex: 0,
              source: ImageIntakeSource.localPicker,
              retention: ImageRetentionMode.transient,
              mimeType: 'image/png',
              byteLength: 6,
              inlineBytes: Uint8List.fromList([0x89, 0x50, 0x4E, 0x47, 1, 2]),
            ),
          ],
        ),
      );
      await tester.pumpAndSettle();
      expect(ble.sentRequests.length, 1);
      expect(ble.sentRequests.single.deviceKey, tagA.deviceKey);

      // Trigger again, switch selected tag from Tag A -> Tag B mid-pick.
      final pickGate3 = Completer<ImageIntakeBatch?>();
      intakeDriver.nextPickGate = pickGate3;
      quickSend.trigger();
      await tester.pump();
      ble.setSelected(tagB);
      pickGate3.complete(
        ImageIntakeBatch(
          source: ImageIntakeSource.localPicker,
          retention: ImageRetentionMode.transient,
          items: [
            IntakeItem(
              id: 'qs-2',
              orderIndex: 0,
              source: ImageIntakeSource.localPicker,
              retention: ImageRetentionMode.transient,
              mimeType: 'image/png',
              byteLength: 6,
              inlineBytes: Uint8List.fromList([0x89, 0x50, 0x4E, 0x47, 3, 4]),
            ),
          ],
        ),
      );
      await tester.pumpAndSettle();

      // Must NOT silently send to replacement Tag B!
      expect(ble.sentRequests.length, 1);
      expect(
        find.text(
          'Selected display changed — confirm target and send from Studio',
        ),
        findsOneWidget,
      );

      await tester.pumpWidget(const SizedBox.shrink());
      await tester.pump();
      await quickSend.dispose();
      ble.dispose();
      intake.dispose();
      await bleDriver.dispose();
    },
  );

  test(
    'OD-147 delayed preview is rejected after privacy downgrade, widget removal, and disposal',
    () async {
      final bleDriver = _StubBleDriver();
      final ble = _ControllableBleController(driver: bleDriver);
      final mocks = StudioMockStore();
      final notifDriver = _DelayedNotificationDriver(
        enabled: true,
        initial: const [
          CapturedNotification(
            key: 'dex-secret',
            packageName: 'com.dexcom.g7',
            appLabel: 'Dexcom G7',
            title: '142 mg/dL',
            text: 'Sensitive reading',
            subText: '',
            postTimeMs: 1000,
            hasLargeIcon: true,
          ),
        ],
      );
      final assetsGate = Completer<NotificationAssets?>();
      notifDriver.assetsGate = assetsGate;

      final widgetDriver = _DelayedWidgetDriver();
      const boundWidget = BoundAndroidWidget(
        appWidgetId: 42,
        label: 'Weather',
        provider: 'com.example.weather/.W',
        packageName: 'com.example.weather',
      );
      widgetDriver.bound.add(boundWidget);

      final feature = AndroidMirrorFeature(
        capabilities: const StudioCapabilities.android(),
        ble: ble,
        mocks: mocks,
        resolveDimensions: () => (width: 200, height: 150),
        resolveDisplayMetrics: () => const DisplayMetricsSpec(
          panelWidth: 200,
          panelHeight: 150,
        ),
        onShowSnack: (_) {},
        createNotificationDriver: () => notifDriver,
        createWidgetDriver: () => widgetDriver,
        injectedRuleStore: MirrorRuleStore(
          persistence: _MemoryRulePersistence(),
        ),
        queryBackgroundStatus: () async => const {},
        enableForegroundScheduler: false,
      );
      await feature.notificationMirror!.initialize();
      await feature.widgetMirror!.refresh();

      // 1. Start delayed notification preview in `full` mode, then downgrade privacy.
      final notifFuture = feature.previewCapturedNotification(
        notifDriver.items.first,
      );
      await Future<void>.delayed(Duration.zero);
      feature.setPrivacyFilter(MirrorPrivacyFilter.icon);
      assetsGate.complete(null);
      await notifFuture;
      expect(feature.lastMirrorPreviewPng, isNull);
      expect(feature.cachedNotifPreviewCount, 0);

      // 2. Start delayed widget snapshot, then remove widget before completion.
      final snapGate = Completer<Uint8List?>();
      widgetDriver.snapshotGate = snapGate;
      final snapFuture = feature.snapshotAndroidWidget(boundWidget);
      await Future<void>.delayed(Duration.zero);
      await feature.removeBoundWidget(boundWidget.appWidgetId);
      snapGate.complete(Uint8List.fromList([0x89, 0x50, 0x4E, 0x47, 1, 2]));
      await snapFuture;
      expect(feature.lastMirrorPreviewPng, isNull);

      // 3. Dispose while a snapshot is in flight -> zero notifications after dispose.
      var notifications = 0;
      feature.addListener(() => notifications += 1);
      widgetDriver.bound.add(boundWidget);
      await feature.widgetMirror!.refresh();
      final snapGate2 = Completer<Uint8List?>();
      widgetDriver.snapshotGate = snapGate2;
      final snapFuture2 = feature.snapshotAndroidWidget(boundWidget);
      await Future<void>.delayed(Duration.zero);
      final countAtDispose = notifications;
      feature.dispose();
      snapGate2.complete(Uint8List.fromList([0x89, 0x50, 0x4E, 0x47, 3, 4]));
      await snapFuture2;
      expect(notifications, countAtDispose);
      expect(feature.lastMirrorPreviewPng, isNull);

      notifDriver.dispose();
      ble.dispose();
      mocks.dispose();
      await bleDriver.dispose();
    },
  );

  testWidgets(
    'OD-147 two shell lifetimes with same injected controllers leave zero leaked listeners and keep backgroundMirrorEntrypoint independent',
    (tester) async {
      expect(backgroundMirrorEntrypoint, isA<Future<void> Function()>());

      final bleDriver = _StubBleDriver();
      final ble = _ControllableBleController(driver: bleDriver);
      final intake = _TrackedIntakeController(
        driver: _DelayedPickIntakeDriver(),
      );
      final mocks = _TrackedMockStore();

      for (var run = 0; run < 2; run++) {
        await tester.pumpWidget(
          OpenDisplayStudioApp(
            capabilities: const StudioCapabilities.portable(),
            bridge: _OfflineBridge(),
            bleController: ble,
            intakeController: intake,
            mockStore: mocks,
            autoDiscoverOnBoot: false,
          ),
        );
        await tester.pumpAndSettle();
        expect(find.byKey(const ValueKey('studio_view')), findsOneWidget);

        await tester.pumpWidget(const SizedBox.shrink());
        await tester.pump();

        // Borrowed controllers survived and all shell listeners were removed.
        expect(ble.hasActiveListeners, isFalse);
        expect(intake.hasActiveListeners, isFalse);
        expect(mocks.hasActiveListeners, isFalse);
      }

      ble.dispose();
      intake.dispose();
      mocks.dispose();
      await bleDriver.dispose();
    },
  );

  testWidgets(
    'OD-143/OD-147 portable gallery playlist advances while viewing Tags with mirror absent',
    (tester) async {
      tester.view.physicalSize = const Size(390, 844);
      tester.view.devicePixelRatio = 1.0;
      addTearDown(() {
        tester.view.resetPhysicalSize();
        tester.view.resetDevicePixelRatio();
      });

      final bleDriver = _StubBleDriver();
      final tag1 = frb_ble.DiscoveredDisplay(
        deviceKey: 'ble:11:11:11:11:11:01',
        scanGeneration: BigInt.one,
        localName: 'Gallery Tag 1',
        rssi: -50,
        hasMsd: true,
      );
      final tag2 = frb_ble.DiscoveredDisplay(
        deviceKey: 'ble:22:22:22:22:22:02',
        scanGeneration: BigInt.one,
        localName: 'Gallery Tag 2',
        rssi: -54,
        hasMsd: true,
      );
      final ble = _ControllableBleController(
        driver: bleDriver,
        initialTags: [tag1, tag2],
      );
      final intake = ImageIntakeController(driver: _DelayedPickIntakeDriver());
      final mocks = StudioMockStore();

      final portableConfig = StudioPlatformConfig.portable(
        autoDiscoverOnBoot: false,
        createNotificationMirrorDriver: () =>
            throw StateError('mirror must not start'),
        createWidgetMirrorDriver: () =>
            throw StateError('widgets must not start'),
        createQuickSendDriver: () =>
            throw StateError('quick send must not start'),
        createMirrorRuleStore: () =>
            throw StateError('mirror rules must not start'),
        queryBackgroundMirrorStatus: () =>
            throw StateError('bg mirror status must not start'),
      );

      await tester.pumpWidget(
        OpenDisplayStudioApp(
          platformConfig: portableConfig,
          bridge: _OfflineBridge(),
          bleController: ble,
          intakeController: intake,
          mockStore: mocks,
        ),
      );
      await tester.pumpAndSettle();

      final playlist = _FakePlaylistProducer(
        entries: [
          _PlaylistEntry(
            id: 'img-A',
            bytes: Uint8List.fromList([0x89, 0x50, 0x4E, 0x47, 1]),
          ),
          _PlaylistEntry(
            id: 'img-B',
            bytes: Uint8List.fromList([0x89, 0x50, 0x4E, 0x47, 2]),
            // Explicit false override on autoContrast; algorithm remains inherited.
            override: const _PlaylistSettings(
              fitMode: 'cover',
              autoContrast: false,
            ),
          ),
          _PlaylistEntry(
            id: 'img-C',
            bytes: Uint8List.fromList([0x89, 0x50, 0x4E, 0x47, 3]),
          ),
        ],
        groupPreset: const _PlaylistSettings(
          fitMode: 'contain',
          autoContrast: true,
          algorithm: 'burkes',
        ),
        targetKeys: [tag1.deviceKey, tag2.deviceKey],
      );

      // Group algorithm change reaches image B while preserving B's explicit false override.
      playlist.groupPreset = const _PlaylistSettings(
        fitMode: 'contain',
        autoContrast: true,
        algorithm: 'ordered',
      );

      // Delay Tag 1 so Tag 2 finishes while Tag 1 is in flight.
      final tag1Gate = Completer<String>();
      ble.delayedUploads[tag1.deviceKey] = tag1Gate;

      // Navigate to Tags before playlist tick fires.
      await tester.tap(find.text('My Tags'));
      await tester.pumpAndSettle();
      expect(find.byKey(const ValueKey('tags_view')), findsOneWidget);

      final dispatchFuture = playlist.advanceAndDispatch(ble);
      await tester.pump();

      // Resize across 768 px while Tag 1 is still delayed.
      tester.view.physicalSize = const Size(1024, 800);
      await tester.pumpAndSettle();
      expect(find.byKey(const ValueKey('tags_view')), findsOneWidget);

      // Cancel ONLY Tag 1's delayed attempt.
      await ble.cancelUpload(deviceKey: tag1.deviceKey);
      final outcomes = await dispatchFuture;

      expect(playlist.currentEntry.id, 'img-B');
      expect(outcomes, {
        tag1.deviceKey: 'cancelled',
        tag2.deviceKey: 'completed',
      });
      expect(ble.sentRequests.length, 2);
      for (final req in ble.sentRequests) {
        expect(req.algorithm, 'ordered');
        expect(req.fitMode, 'cover');
        expect(req.autoContrast, isFalse);
      }

      // Pause/resume produces no extra transmission.
      tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.inactive);
      await tester.pump();
      tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.hidden);
      await tester.pump();
      tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.paused);
      await tester.pump();
      tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.hidden);
      await tester.pump();
      tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.inactive);
      await tester.pump();
      tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.resumed);
      await tester.pumpAndSettle();
      expect(ble.sentRequests.length, 2);

      await tester.pumpWidget(const SizedBox.shrink());
      await tester.pump();
      ble.dispose();
      intake.dispose();
      mocks.dispose();
      await bleDriver.dispose();
    },
  );

  test(
    'OD-143 delayed emulator rendezvous rejects stale profile, deduplicates offers, isolates proxy vs physical ack, and drops late receipts after cancel',
    () async {
      final libCandidates = [
        '../target/debug/libod_bridge.so',
        'target/debug/libod_bridge.so',
      ];
      final libPath = libCandidates
          .where((p) => File(p).existsSync())
          .map((p) => File(p).absolute.path)
          .firstOrNull;
      if (libPath == null) {
        return;
      }
      if (!RustLib.instance.initialized) {
        await RustLib.init(externalLibrary: ExternalLibrary.open(libPath));
      }
      final ownerId = frb.bleAllocateOwnerId();
      final rendezvous = _FakeRendezvousCoordinator(ownerId: ownerId);
      final bleDriver = _StubBleDriver();
      final localTag = frb_ble.DiscoveredDisplay(
        deviceKey: 'ble:33:33:33:33:33:01',
        scanGeneration: BigInt.one,
        localName: 'Local Tag',
        rssi: -48,
        hasMsd: true,
      );
      final ble = _ControllableBleController(
        driver: bleDriver,
        initialTags: [localTag],
      );

      // 1. Submit logical proxy destination with no reachable route -> 0 production leases.
      final proxyReq = rendezvous.submitDeferred(
        requestId: 'req-proxy-1',
        targetId: 'emu-proxy-1',
        sourceBytes: Uint8List.fromList([0x89, 0x50, 0x4E, 0x47, 42]),
        initialProfileRevision: 1,
        isProxyForPhysicalPanel: true,
      );
      expect(frb.transportActiveLeaseCount(), 0);
      expect(frb.transportIsTargetLeased(canonicalTargetId: 'emu-proxy-1'), isFalse);
      expect(rendezvous.totalDeviceLeasesDuringWait, 0);

      // 2. Complete an unrelated local send while remote request waits.
      final localReport = await ble.sendTestPattern(
        deviceKeyOverride: localTag.deviceKey,
        encodedImage: Uint8List.fromList([0x89, 0x50, 0x4E, 0x47, 7]),
      );
      expect(localReport?.outcome, 'completed');

      // 3. Stale binding cannot claim the remote delivery.
      final wrongBinding = await rendezvous.onEmulatorOffer(
        requestId: 'req-proxy-1',
        liveProfileRevision: 2,
        claimingBindingId: 'stale-binding',
        activeBindingId: 'binding-v2',
      );
      expect(wrongBinding, isFalse);

      // 4. Remote profile changes (rev 1 -> rev 2), then emulator offers twice concurrently.
      final offers = await Future.wait([
        rendezvous.onEmulatorOffer(
          requestId: 'req-proxy-1',
          liveProfileRevision: 2,
          claimingBindingId: 'binding-v2',
          activeBindingId: 'binding-v2',
        ),
        rendezvous.onEmulatorOffer(
          requestId: 'req-proxy-1',
          liveProfileRevision: 2,
          claimingBindingId: 'binding-v2',
          activeBindingId: 'binding-v2',
        ),
      ]);
      expect(offers.where((ok) => ok).length, 1);
      expect(proxyReq.rerenderCount, 1);
      expect(proxyReq.renderedProfileRevision, 2);
      expect(proxyReq.transferCount, 1);
      expect(proxyReq.emulatorCommitted, isTrue);

      // Proxy ack alone must NOT advance physical panel refresh counter.
      expect(proxyReq.physicalConfirmed, isFalse);
      expect(proxyReq.panelRefreshCounter, 0);

      // Separate physical confirmation advances panel refresh counter once.
      expect(rendezvous.onPhysicalConfirmation('req-proxy-1'), isTrue);
      expect(proxyReq.physicalConfirmed, isTrue);
      expect(proxyReq.panelRefreshCounter, 1);
      expect(rendezvous.onPhysicalConfirmation('req-proxy-1'), isFalse);

      // 5. Emulator-only target commits panel refresh on emulator ack.
      final emuOnlyReq = rendezvous.submitDeferred(
        requestId: 'req-emu-only',
        targetId: 'emu-standalone',
        sourceBytes: Uint8List.fromList([0x89, 0x50, 0x4E, 0x47, 99]),
        initialProfileRevision: 1,
        isProxyForPhysicalPanel: false,
      );
      expect(
        await rendezvous.onEmulatorOffer(
          requestId: 'req-emu-only',
          liveProfileRevision: 1,
          claimingBindingId: 'binding-emu',
          activeBindingId: 'binding-emu',
        ),
        isTrue,
      );
      expect(emuOnlyReq.emulatorCommitted, isTrue);
      expect(emuOnlyReq.panelRefreshCounter, 1);

      // 6. Cancel a pending request and deliver a late receipt -> dropped cleanly.
      final cancelledReq = rendezvous.submitDeferred(
        requestId: 'req-cancel-1',
        targetId: 'emu-proxy-1',
        sourceBytes: Uint8List.fromList([0x89, 0x50, 0x4E, 0x47, 55]),
        initialProfileRevision: 2,
        isProxyForPhysicalPanel: true,
      );
      rendezvous.cancel('req-cancel-1');
      expect(
        await rendezvous.onEmulatorOffer(
          requestId: 'req-cancel-1',
          liveProfileRevision: 2,
          claimingBindingId: 'binding-v2',
          activeBindingId: 'binding-v2',
        ),
        isFalse,
      );
      expect(rendezvous.onPhysicalConfirmation('req-cancel-1'), isFalse);
      expect(cancelledReq.emulatorCommitted, isFalse);
      expect(cancelledReq.panelRefreshCounter, 0);
      expect(frb.transportActiveLeaseCount(), 0);

      ble.dispose();
      await bleDriver.dispose();
    },
  );

  testWidgets(
    'OD-147 desktop widgetsOnly shows scoped Saved Auto-Mirror Rules, hides Add Alert when notificationMirror=false, and disabling widgets drops delayed snapshot',
    (tester) async {
      tester.view.physicalSize = const Size(1100, 820);
      tester.view.devicePixelRatio = 1.0;
      addTearDown(() {
        tester.view.resetPhysicalSize();
        tester.view.resetDevicePixelRatio();
      });

      final bleDriver = _StubBleDriver();
      final tag = frb_ble.DiscoveredDisplay(
        deviceKey: 'ble:AA:BB:CC:DD:EE:11',
        scanGeneration: BigInt.one,
        localName: 'Office 7.5',
        rssi: -48,
        hasMsd: true,
      );
      final ble = _ControllableBleController(
        driver: bleDriver,
        initialTags: [tag],
      );
      const clockWidget = BoundAndroidWidget(
        appWidgetId: 77,
        label: 'Desk Clock',
        provider: 'com.example/.ClockWidget',
        packageName: 'com.example',
      );
      final widgetDriver = _DelayedWidgetDriver()..bound.add(clockWidget);
      await tester.runAsync(ensureTestRustLib);
      final ruleStore = MirrorRuleStore(persistence: _MemoryRulePersistence());
      await tester.runAsync(() async {
        await ruleStore.upsert(
          MirrorRule(
            id: MirrorRule.widgetId(77),
            kind: MirrorRuleKind.widget,
            sourceId: '77',
            label: 'Desk Clock',
            targetDeviceKeys: [tag.deviceKey],
            minIntervalSeconds: 300,
          ),
        );
        await ruleStore.upsert(
          MirrorRule(
            id: MirrorRule.notificationId('com.dexcom.g7'),
            kind: MirrorRuleKind.notification,
            sourceId: 'com.dexcom.g7',
            label: 'Dexcom G7',
            targetDeviceKeys: [tag.deviceKey],
            minIntervalSeconds: 60,
          ),
        );
      });

      final config = StudioPlatformConfig(
        capabilities: const StudioCapabilities(
          notificationMirror: false,
          widgetMirror: true,
          quickSend: false,
          galleryInput: false,
        ),
        autoDiscoverOnBoot: false,
        enableForegroundMirrorScheduler: false,
        createWidgetMirrorDriver: () => widgetDriver,
        createMirrorRuleStore: () => ruleStore,
        queryBackgroundMirrorStatus: () async => const {},
      );

      await tester.pumpWidget(
        OpenDisplayStudioApp(
          platformConfig: config,
          initialDestination: StudioDestination.widgets,
          bridge: _OfflineBridge(),
          bleController: ble,
          mirrorRuleStore: ruleStore,
        ),
      );
      await tester.pumpAndSettle();

      // Desktop widgetsOnly renders Saved Auto-Mirror Rules + Run Now, scoped to widget/layout rules!
      expect(find.byKey(const ValueKey('widgets_view')), findsOneWidget);
      expect(find.text('Saved Auto-Mirror Rules'), findsOneWidget);
      expect(find.text('Run Now'), findsOneWidget);
      expect(find.text('Dexcom G7'), findsNothing);
      // Start an in-flight widget snapshot, then disable Widget Mirroring before it resolves.
      final snapGate = Completer<Uint8List?>();
      widgetDriver.snapshotGate = snapGate;
      await tester.tap(find.text('Snapshot'));
      await tester.pump();
      await tester.tap(find.text('Enable Widget Mirroring'));
      await tester.pump();

      // Complete delayed snapshot AFTER widgets disabled -> must be rejected!
      snapGate.complete(Uint8List.fromList([0x89, 0x50, 0x4E, 0x47, 1, 2, 3]));
      await tester.pumpAndSettle();
      expect(find.text('Open in Studio'), findsNothing);

      // Scroll down to WidgetLayoutEditorCard: notificationMirror=false hides 'Add Alert'.
      await tester.drag(
        find.byKey(const ValueKey('widgets_view')),
        const Offset(0, -600),
      );
      await tester.pumpAndSettle();
      expect(find.text('Add Widget'), findsOneWidget);
      expect(find.text('Add Alert'), findsNothing);

      await tester.pumpWidget(const SizedBox.shrink());
      await tester.pump();
      ruleStore.dispose();
      ble.dispose();
      await bleDriver.dispose();
    },
  );
}
